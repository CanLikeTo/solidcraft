//! Unit, lifecycle, and child-process tests for native `--serve` startup, workspace locking,
//! cached status, autonomous worker/timer settlement, and graceful shutdown (M1/T03).

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use solidcraft_remote_protocol::{IntentOutcome, ProofAction, ProofIntentRequest, RefusalCode, ToolPresentation};
use solidcraft_ui_egui::hosted::field_node_id;
use solidcraft_ui_intent::{
    Act, Action, ActionRef, ActionSetPurpose, Availability, Effect, Hints, InstanceEpoch, Intent, Module, ModuleId, Node, NodeId, NodeKind, Outcome,
    Phase, Role, Text, UiAction, ValueData,
};

use super::cli::{DEFAULT_LISTEN_ADDR, LaunchMode, ServeArgs, ServeInfo, classify_launch, parse_loopback_listen};
use super::lifecycle::{
    ActiveOperationPhase, HostedRuntime, LifecyclePhase, PersistenceCapability, RuntimeConfig, ServeError, SubmitError, TimerKey,
};
use super::signals::SignalGuard;
use super::workspace::{HostedWorkspace, IMPORT_CACHE_DIR_NAME, LOCK_FILE_NAME, SERVER_META_DIR, WorkspaceError};

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("solidcraft-serve-test-{label}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// Shared single-process workspace for in-process `HostedRuntime` tests (because process-wide
/// `IMPORT_CACHE_DIR` is pinned once per process). Serialized by a mutex so parallel test threads
/// never contend on the same lock unintentionally.
fn shared_process_workspace() -> &'static (Mutex<()>, PathBuf) {
    static SHARED: OnceLock<(Mutex<()>, PathBuf)> = OnceLock::new();
    SHARED.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("solidcraft-serve-shared-ws-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (Mutex::new(()), dir)
    })
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pred()
}

#[cfg(target_os = "linux")]
fn current_process_thread_count() -> Option<usize> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| line.strip_prefix("Threads:")?.trim().parse::<usize>().ok())
}

#[cfg(target_os = "linux")]
fn current_process_thread_names() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc/self/task") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            names.push(comm.trim().to_owned());
        }
    }
    names
}

#[cfg(target_os = "linux")]
fn lingering_serve_threads() -> Vec<String> {
    current_process_thread_names()
        .into_iter()
        .filter(|name| matches!(name.as_str(), "solidcraft-host" | "solidcraft-serv" | "solidcraft-rend" | "apply" | "feature edit"))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. CLI dispatch, loopback validation, and flag conflict tests
// ---------------------------------------------------------------------------

#[test]
fn cli_preserves_desktop_cli_mcp_gpu_probe_and_positional_dispatch() {
    let bin = OsString::from("solidcraft");
    let cli_bin = OsString::from("solidcraft-cli");

    assert_eq!(classify_launch(Some(&bin), &os(&[])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["part.sc"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--sample"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--control", "9999", "part.sc"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--open-url", "solidcraft://workshop/a"])), Ok(LaunchMode::Desktop));
    // Option values and filenames after `--` must not be mistaken for serve flags.
    assert_eq!(classify_launch(Some(&bin), &os(&["--", "--serve"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--", "--workspace", "foo"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--theme-file", "--serve"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--open-url", "--serve"])), Ok(LaunchMode::Desktop));
    assert_eq!(classify_launch(Some(&bin), &os(&["--control", "--listen"])), Ok(LaunchMode::Desktop));

    // Existing `--cli`, `solidcraft-cli`, MCP, and `--gpu-probe` paths stay intact.
    assert_eq!(classify_launch(Some(&cli_bin), &os(&["mcp", "--headless"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&cli_bin), &os(&["--serve"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&bin), &os(&["--cli", "commands", "solid.box"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&bin), &os(&["--cli", "mcp", "--headless"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&bin), &os(&["--cli", "run", "--out", "--serve"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&bin), &os(&["--cli", "run", "--", "--serve"])), Ok(LaunchMode::Cli));
    assert_eq!(classify_launch(Some(&bin), &os(&["--gpu-probe", "vulkan"])), Ok(LaunchMode::GpuProbe));
}

#[test]
fn cli_parses_serve_defaults_loopback_and_help_version() {
    let bin = OsString::from("solidcraft");

    assert_eq!(
        classify_launch(Some(&bin), &os(&["--serve", "--workspace", "./workspace"])),
        Ok(LaunchMode::Serve(ServeArgs { listen: DEFAULT_LISTEN_ADDR, workspace: PathBuf::from("./workspace"), token_file: None }))
    );
    assert_eq!(
        classify_launch(Some(&bin), &os(&["--serve", "--workspace", "./workspace", "--listen", "127.0.0.1:0"])),
        Ok(LaunchMode::Serve(ServeArgs {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            workspace: PathBuf::from("./workspace"),
            token_file: None,
        }))
    );
    assert_eq!(
        classify_launch(Some(&bin), &os(&["--serve", "--workspace=/abs/ws", "--listen=[::1]:0", "--token-file=/private/token"])),
        Ok(LaunchMode::Serve(ServeArgs {
            listen: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
            workspace: PathBuf::from("/abs/ws"),
            token_file: Some(PathBuf::from("/private/token")),
        }))
    );
    assert_eq!(classify_launch(Some(&bin), &os(&["--serve", "--help"])), Ok(LaunchMode::ServeInfo(ServeInfo::Help)));
    assert_eq!(classify_launch(Some(&bin), &os(&["--serve", "-h"])), Ok(LaunchMode::ServeInfo(ServeInfo::Help)));
    assert_eq!(classify_launch(Some(&bin), &os(&["--serve", "--version"])), Ok(LaunchMode::ServeInfo(ServeInfo::Version)));
    assert_eq!(classify_launch(Some(&bin), &os(&["--serve", "-V"])), Ok(LaunchMode::ServeInfo(ServeInfo::Version)));
}

#[test]
fn cli_rejects_conflicts_stray_flags_non_loopback_and_hostnames() {
    let bin = OsString::from("solidcraft");

    let conflict_cases: &[&[&str]] = &[
        &["--cli", "--serve", "--workspace", "/tmp/w"],
        &["--cli", "--debug", "--serve"],
        &["--cli", "--listen", "127.0.0.1:8080"],
        &["--cli", "--workspace", "/tmp/w"],
        &["--gpu-probe", "--serve"],
        &["--gpu-probe", "vulkan", "--serve"],
        &["--serve", "--workspace", "/tmp/w", "--cli"],
        &["--serve", "--workspace", "/tmp/w", "--gpu-probe"],
        &["--serve", "--workspace", "/tmp/w", "--sample"],
        &["--serve", "--workspace", "/tmp/w", "--control", "9999"],
        &["--serve", "--workspace", "/tmp/w", "--safe-mode"],
        &["--serve", "--workspace", "/tmp/w", "--new-instance"],
        &["--serve", "--workspace", "/tmp/w", "--read-only"],
        &["--serve", "--workspace", "/tmp/w", "--theme-file", "t.json"],
        &["--serve", "--workspace", "/tmp/w", "--view", "model"],
        &["--serve", "--workspace", "/tmp/w", "--open-url", "solidcraft://workshop/a"],
        &["--open-url", "solidcraft://workshop/a", "--serve", "--workspace", "/tmp/w"],
        &["--serve", "--workspace", "/tmp/w", "--crash-log"],
        &["--serve", "--workspace", "/tmp/w", "--debug"],
        &["--serve", "--workspace", "/tmp/w", "--max-file-size", "2GB"],
        &["--serve", "--workspace", "/tmp/w", "--max-file-size=2GB"],
        &["--serve", "--workspace", "/tmp/w", "part.sc"],
        &["--serve", "--workspace", "/tmp/w", "--", "part.sc"],
        &["--listen", "127.0.0.1:8080"],
        &["--workspace", "/tmp/w"],
        &["--token-file", "/tmp/credential"],
        &["--serve", "--workspace", "/tmp/w", "--token-file"],
        &["--serve", "--workspace", "/tmp/w", "--token-file="],
        &["--serve", "--workspace", "/tmp/w", "--token-file", "/tmp/a", "--token-file=/tmp/b"],
        &["--cli", "--token-file=/tmp/credential"],
        &["--serve"],
        &["--serve", "--listen", "127.0.0.1:0"],
        &["--serve", "--workspace", "/tmp/a", "--workspace", "/tmp/b"],
        &["--serve", "--workspace", "/tmp/a", "--listen", "127.0.0.1:0", "--listen", "127.0.0.1:0"],
    ];
    for case in conflict_cases {
        let res = classify_launch(Some(&bin), &os(case));
        assert!(res.is_err(), "expected error for {case:?}, got {res:?}");
    }

    for bad_listen in ["localhost:8080", "example.com:8080", "0.0.0.0:8080", "[::]:8080", "192.168.1.5:8080", "10.0.0.1:8080", "127.0.0.1", ""] {
        assert!(parse_loopback_listen(bad_listen).is_err(), "expected `{bad_listen}` to be rejected");
    }
    assert!(parse_loopback_listen("127.0.0.1:8080").is_ok());
    assert!(parse_loopback_listen("127.0.0.42:0").is_ok());
    assert!(parse_loopback_listen("[::1]:8080").is_ok());
    assert!(parse_loopback_listen("[::1]:0").is_ok());
}

// ---------------------------------------------------------------------------
// 2. Workspace creation, privacy, symlinks, confinement, and exclusive lock
// ---------------------------------------------------------------------------

#[test]
fn workspace_creates_privately_confines_scope_and_enforces_exclusive_lock() {
    let base = temp_dir("ws-lock");
    let ws_path = base.join("private-ws");
    let outside = base.join("outside.sc");
    let cwd_before = std::env::current_dir().unwrap();

    let ws = HostedWorkspace::acquire(&ws_path).expect("missing workspace created privately");
    assert_eq!(std::env::current_dir().unwrap(), cwd_before, "workspace acquire must not change CWD");
    assert!(ws.root().is_absolute());
    assert_eq!(ws.server_dir(), ws.root().join(SERVER_META_DIR));
    assert_eq!(ws.lock_path(), ws.server_dir().join(LOCK_FILE_NAME));
    assert_eq!(ws.import_cache_dir(), ws.server_dir().join(IMPORT_CACHE_DIR_NAME));
    assert!(ws.is_reserved_internal_path(ws.server_dir()));
    assert!(ws.is_reserved_internal_path(ws.lock_path()));
    assert!(!ws.is_reserved_internal_path(&ws.root().join("design.sc")));
    assert!(!ws.path_scope().follows_open_design(), "hosted PathScope must not follow open designs");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(ws.root()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(ws.server_dir()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(ws.import_cache_dir()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(ws.lock_path()).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // VFS scope confines inside root and refuses outside paths.
    solidcraft_engine::io::vfs::scoped(Some(ws.path_scope()), || {
        assert!(solidcraft_engine::io::vfs::check(&ws.root().join("part.sc").to_string_lossy()).is_ok());
        assert!(solidcraft_engine::io::vfs::check(&outside.to_string_lossy()).is_err());
    });

    // Second acquire on same path fails with AlreadyLocked.
    match HostedWorkspace::acquire(&ws_path) {
        Err(WorkspaceError::AlreadyLocked { .. }) => {}
        other => panic!("expected AlreadyLocked, got {:?}", other.err()),
    }

    // Canonical symlink alias of the workspace contends on the exact same lock.
    #[cfg(unix)]
    {
        let alias = base.join("ws-alias");
        std::os::unix::fs::symlink(ws.root(), &alias).unwrap();
        match HostedWorkspace::acquire(&alias) {
            Err(WorkspaceError::AlreadyLocked { .. }) => {}
            other => panic!("expected AlreadyLocked via symlink alias, got {:?}", other.err()),
        }
    }

    let lock_path = ws.lock_path().to_path_buf();
    drop(ws);
    // Lock file stays in place after release (no delete/recreate race), and reacquisition succeeds.
    assert!(lock_path.is_file(), "lock file must stay in place after release");
    let ws2 = HostedWorkspace::acquire(&ws_path).expect("workspace lock reacquired after release");
    drop(ws2);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn workspace_rejects_unprivate_dir_and_internal_symlinks_without_modifying_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let base = temp_dir("ws-reject");
    fs::create_dir_all(&base).unwrap();

    // 1. Existing directory with 0755 must be refused and left at 0755 (never chmodded).
    let public_ws = base.join("public-ws");
    fs::create_dir(&public_ws).unwrap();
    fs::set_permissions(&public_ws, fs::Permissions::from_mode(0o755)).unwrap();
    let err = HostedWorkspace::acquire(&public_ws).err().expect("0755 workspace must fail");
    assert!(matches!(err, WorkspaceError::UnsuitableDirectory { .. }), "got {err}");
    assert_eq!(fs::metadata(&public_ws).unwrap().permissions().mode() & 0o777, 0o755, "must not alter existing permissions");

    // 2. Existing regular file fails clearly.
    let regular_file = base.join("not-a-dir");
    fs::write(&regular_file, b"hi").unwrap();
    assert!(matches!(HostedWorkspace::acquire(&regular_file), Err(WorkspaceError::UnsuitableDirectory { .. })));

    // 3. Broken symlink fails clearly.
    let dangling = base.join("dangling");
    std::os::unix::fs::symlink(base.join("nonexistent-target"), &dangling).unwrap();
    assert!(matches!(HostedWorkspace::acquire(&dangling), Err(WorkspaceError::UnsuitableDirectory { .. })));

    // 4. Symlinked internal `.solidcraft-server` directory is rejected.
    let symlink_meta_ws = base.join("symlink-meta-ws");
    fs::create_dir(&symlink_meta_ws).unwrap();
    fs::set_permissions(&symlink_meta_ws, fs::Permissions::from_mode(0o700)).unwrap();
    let external_target = base.join("external-meta");
    fs::create_dir(&external_target).unwrap();
    fs::set_permissions(&external_target, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&external_target, symlink_meta_ws.join(SERVER_META_DIR)).unwrap();
    assert!(matches!(HostedWorkspace::acquire(&symlink_meta_ws), Err(WorkspaceError::SymlinkRejected { .. })));

    // 5. Symlinked `.solidcraft-server/lock` file is rejected.
    let symlink_lock_ws = base.join("symlink-lock-ws");
    fs::create_dir(&symlink_lock_ws).unwrap();
    fs::set_permissions(&symlink_lock_ws, fs::Permissions::from_mode(0o700)).unwrap();
    let meta_dir = symlink_lock_ws.join(SERVER_META_DIR);
    fs::create_dir(&meta_dir).unwrap();
    fs::set_permissions(&meta_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let outside_lock = base.join("outside.lock");
    fs::write(&outside_lock, b"").unwrap();
    fs::set_permissions(&outside_lock, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&outside_lock, meta_dir.join(LOCK_FILE_NAME)).unwrap();
    assert!(matches!(HostedWorkspace::acquire(&symlink_lock_ws), Err(WorkspaceError::SymlinkRejected { .. })));

    let _ = fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 3. HostedRuntime lifecycle: status, workers, WakeAfter timers, shutdown,
//    repeated startup/shutdown, and listener handoff
// ---------------------------------------------------------------------------

struct WakeProbeModule {
    id: ModuleId,
    instance: Arc<AtomicU64>,
    wake_ms: u64,
    describe_calls: Arc<AtomicUsize>,
    armed_at_now: Arc<Mutex<Option<f64>>>,
    woken_after_delay: Arc<AtomicBool>,
}

impl Module<solidcraft_ui_egui::SolveApp> for WakeProbeModule {
    fn id(&self) -> &ModuleId {
        &self.id
    }

    fn role(&self) -> Role {
        Role::StatusLine
    }

    fn instance(&self) -> InstanceEpoch {
        InstanceEpoch { module: self.id.as_str().to_owned(), instance: self.instance.load(Ordering::SeqCst) }
    }

    fn describe(&self, cx: &solidcraft_ui_egui::SolveApp) -> Node {
        self.describe_calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(armed) = self.armed_at_now.lock()
            && let Some(t0) = *armed
            && (cx.now - t0) * 1000.0 >= (self.wake_ms as f64) * 0.5
        {
            self.woken_after_delay.store(true, Ordering::SeqCst);
        }
        let trigger = self.id.as_node_id().child("arm").unwrap();
        Node {
            id: self.id.as_node_id().clone(),
            kind: NodeKind::ActionSet {
                purpose: ActionSetPurpose::Exit,
                label: None,
                reorder: None,
                children: vec![Node {
                    id: trigger,
                    kind: NodeKind::Action(Action {
                        label: Text::User("Arm".into()),
                        icon: None,
                        action: ActionRef::Ui(UiAction::Toggle),
                        availability: Availability::Enabled,
                        checked: None,
                        pressed: false,
                        busy: false,
                        help: None,
                        shortcut: None,
                    }),
                    hints: Hints::default(),
                }],
            },
            hints: Hints::default(),
        }
    }

    fn handle(&mut self, cx: &mut solidcraft_ui_egui::SolveApp, _intent: Intent) -> Outcome {
        if let Ok(mut armed) = self.armed_at_now.lock() {
            *armed = Some(cx.now);
        }
        Outcome { effects: vec![Effect::WakeAfter { ms: self.wake_ms }], ..Default::default() }
    }
}

#[test]
fn hosted_runtime_end_to_end_lifecycle_status_workers_timers_shutdown_and_repeat() {
    let (guard_lock, ws_dir) = shared_process_workspace();
    let _serial = guard_lock.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Repeated startup/shutdown verifies fresh server_epoch, listener handoff, lock release,
    //    and bounded thread lifecycle (no lingering owner/signal/worker/render threads).
    let mut epochs = Vec::new();

    for _ in 0..4 {
        let mut runtime = HostedRuntime::start(RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone()))
            .expect("hosted runtime starts cleanly");
        let status = runtime.status();
        assert_eq!(status.phase, LifecyclePhase::Ready);
        assert!(!status.cancel_running_operation, "R1 advertises cancel_running_operation: false");
        assert!(status.admitting);
        assert_eq!(status.persistence.capability, PersistenceCapability::InMemoryOnly);
        assert!(!status.persistence.recovery_available);
        assert!(!status.persistence.has_unsaved_changes);
        assert!(runtime.bound_addr().port() > 0, "ephemeral port 0 must report assigned port");
        assert_eq!(status.bound_addr, runtime.bound_addr());
        epochs.push(status.server_epoch.clone());

        // Listener can be taken directly by T04 without close-and-rebind.
        let taken = runtime.take_listener().expect("listener retained until taken");
        assert_eq!(taken.local_addr().unwrap(), runtime.bound_addr());
        assert!(runtime.take_listener().is_none());

        let report = runtime.shutdown(Duration::from_secs(5)).expect("clean shutdown");
        assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
        assert_eq!(report.final_status.active_worker_count, 0);
        drop(taken);
    }
    epochs.sort();
    epochs.dedup();
    assert_eq!(epochs.len(), 4, "each startup must generate a fresh random server_epoch");

    #[cfg(target_os = "linux")]
    assert!(
        wait_until(Duration::from_secs(2), || lingering_serve_threads().is_empty()),
        "lingering hosted/worker/render threads after repeated startup/shutdown: {:?}",
        lingering_serve_threads()
    );

    // 2. Explicit port bind conflict fails clearly without silently picking another port.
    let occupied = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let occupied_addr = occupied.local_addr().unwrap();
    let bind_err = HostedRuntime::start(RuntimeConfig::new(occupied_addr, ws_dir.clone())).err().expect("occupied port must fail");
    assert!(matches!(bind_err, ServeError::BindFailed { addr, .. } if addr == occupied_addr));
    drop(occupied);

    // 3. In-process switch to a DIFFERENT workspace cache root fails clearly instead of silently
    //    reusing the earlier pinned cache directory.
    let other_ws = temp_dir("other-cache-root");
    let conflict_err = HostedRuntime::start(RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), other_ws.clone()))
        .err()
        .expect("different workspace cache root must be rejected in same process");
    assert!(matches!(conflict_err, ServeError::ImportCacheConflict { .. }), "got {conflict_err}");
    let _ = fs::remove_dir_all(&other_ws);

    // 4. Non-blocking cached status + single-operation Busy refusal during a deliberately long
    //    SYNCHRONOUS owner-thread operation.
    let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone());
    cfg.apply_off_thread = Some(Duration::ZERO);
    let runtime = HostedRuntime::start(cfg).expect("start hosted runtime");
    let handle = runtime.handle();

    let (sync_entered_tx, sync_entered_rx) = mpsc::channel::<()>();
    let (sync_release_tx, sync_release_rx) = mpsc::channel::<()>();
    let handle_sync = handle.clone();
    let sync_caller = std::thread::spawn(move || {
        handle_sync.submit_owner_probe("long_sync_op", move |_controller, _timers| {
            let _ = sync_entered_tx.send(());
            let _ = sync_release_rx.recv();
        })
    });
    sync_entered_rx.recv_timeout(Duration::from_secs(5)).expect("owner entered long sync op");

    let t0 = Instant::now();
    let during_sync = handle.status();
    assert!(t0.elapsed() < Duration::from_millis(200), "cached status read must not block on owner thread");
    assert_eq!(during_sync.phase, LifecyclePhase::Ready);
    assert!(matches!(
        during_sync.active_operation,
        Some(ref op) if op.label == "long_sync_op" && op.phase == ActiveOperationPhase::OwnerRunning
    ));
    let busy_res = handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } });
    assert!(matches!(busy_res, Err(SubmitError::Busy { admitted: false, .. })), "concurrent write must be rejected busy/unadmitted");

    sync_release_tx.send(()).unwrap();
    sync_caller.join().unwrap().expect("long sync op finished");
    assert!(handle.status().active_operation.is_none());

    // 5. Autonomous off-thread `Applying` worker completion WITHOUT manual Tick or HTTP poll.
    let (apply_entered_tx, apply_entered_rx) = mpsc::channel::<()>();
    let (apply_release_tx, apply_release_rx) = mpsc::channel::<()>();
    let apply_entered_tx = Arc::new(Mutex::new(apply_entered_tx));
    let apply_release_rx = Arc::new(Mutex::new(apply_release_rx));
    let hook_entered = Arc::clone(&apply_entered_tx);
    let hook_release = Arc::clone(&apply_release_rx);
    handle
        .submit_owner_probe("install_apply_hook", move |controller, _timers| {
            controller.set_apply_hook(Some(Arc::new(move || {
                if let Ok(tx) = hook_entered.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = hook_release.lock() {
                    let _ = rx.recv();
                }
            })));
        })
        .unwrap();

    let opened =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
        panic!("expected Supported Box");
    };
    let ep1 = described.instance;
    for (field, expr) in [("length", "20"), ("width", "10"), ("height", "5")] {
        let reply = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent {
                        node: field_node_id(&[], field).unwrap(),
                        instance: ep1.clone(),
                        act: Act::Set(ValueData::Expression(expr.into())),
                        phase: Phase::Commit,
                    },
                },
            })
            .unwrap();
        assert_eq!(reply.outcome, IntentOutcome::Updated);
    }

    let ok_reply = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep1, act: Act::Activate, phase: Phase::Commit },
            },
        })
        .unwrap();
    assert_eq!(ok_reply.outcome, IntentOutcome::Pending);
    apply_entered_rx.recv_timeout(Duration::from_secs(5)).expect("apply worker started");

    // While off-thread apply is running, cached status stays readable and reports BackgroundComputing,
    // and concurrent mutations are refused as Busy (unadmitted).
    let during_apply = handle.status();
    assert!(matches!(
        during_apply.active_operation,
        Some(ref op) if op.phase == ActiveOperationPhase::BackgroundComputing
    ));
    assert_eq!(during_apply.active_worker_count, 1);
    assert!(matches!(
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::Undo }),
        Err(SubmitError::Busy { admitted: false, .. })
    ));

    // Release apply worker and DO NOT send any Tick or command — observe autonomous settlement!
    apply_release_tx.send(()).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let st = handle.status();
            st.active_operation.is_none() && st.last_completed.body_count == 1
        }),
        "off-thread apply must settle autonomously without manual Tick or HTTP polling; status={:?}",
        handle.status()
    );
    let settled = handle.status();
    assert!((settled.last_completed.total_volume_mm3 - 1000.0).abs() < 1e-3);
    assert_eq!(settled.active_worker_count, 0);
    assert!(settled.worker_completions_processed >= 1);
    assert!(settled.persistence.has_unsaved_changes);

    // Clear apply hook for subsequent timer test.
    handle.submit_owner_probe("clear_apply_hook", |controller, _| controller.set_apply_hook(None)).unwrap();

    // 6. Autonomous `Effect::WakeAfter` timer scheduling, coalescing, and stale tool-timer retirement.
    let probe_id = ModuleId::new("wake_probe").unwrap();
    let probe_instance = Arc::new(AtomicU64::new(1));
    let describe_calls = Arc::new(AtomicUsize::new(0));
    let woken_after_delay = Arc::new(AtomicBool::new(false));
    let reg_id = probe_id.clone();
    let reg_inst = Arc::clone(&probe_instance);
    let reg_calls = Arc::clone(&describe_calls);
    let reg_woken = Arc::clone(&woken_after_delay);
    handle
        .submit_owner_probe("register_wake_probe", move |controller, _| {
            controller.register_ui_module(Box::new(WakeProbeModule {
                id: reg_id,
                instance: reg_inst,
                wake_ms: 40,
                describe_calls: reg_calls,
                armed_at_now: Arc::new(Mutex::new(None)),
                woken_after_delay: reg_woken,
            }));
        })
        .unwrap();

    let arm_intent = Intent {
        node: NodeId::new("wake_probe/arm").unwrap(),
        instance: InstanceEpoch { module: "wake_probe".into(), instance: 1 },
        act: Act::Activate,
        phase: Phase::Commit,
    };
    let wakeups_before = handle.status().timer_wakeups_processed;
    // Submit twice immediately -> coalesced to 1 timer in bounded table.
    let eff1 = handle.submit_ui_intent(arm_intent.clone()).unwrap().unwrap();
    assert!(eff1.iter().any(|e| matches!(e.effect, Effect::WakeAfter { ms: 40 })));
    let _ = handle.submit_ui_intent(arm_intent).unwrap().unwrap();
    assert_eq!(handle.status().pending_timer_count, 1, "same module/instance WakeAfter must coalesce");

    assert!(
        wait_until(Duration::from_secs(3), || {
            woken_after_delay.load(Ordering::SeqCst) && handle.status().timer_wakeups_processed > wakeups_before
        }),
        "WakeAfter timer must fire autonomously without HTTP polling; status={:?}",
        handle.status()
    );
    assert_eq!(handle.status().pending_timer_count, 0);

    // Stale tool-instance timer retirement: open Box, schedule a ToolInstance timer far in the
    // future, close Box via Cancel, verify timer is retired immediately.
    let opened_for_timer =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described: timer_desc, .. } = opened_for_timer.snapshot.tool else {
        panic!("expected Supported Box");
    };
    let timer_epoch = timer_desc.instance;
    let tool_inst_num = timer_epoch.instance;
    handle
        .submit_owner_probe("arm_tool_timer", move |_controller, timers| {
            let _ = timers.schedule(TimerKey::ToolInstance { instance: tool_inst_num }, Instant::now() + Duration::from_secs(60));
        })
        .unwrap();
    assert_eq!(handle.status().pending_timer_count, 1);
    let cancelled = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent {
                    node: NodeId::new("tool_panel/actions/cancel").unwrap(),
                    instance: timer_epoch,
                    act: Act::Activate,
                    phase: Phase::Commit,
                },
            },
        })
        .unwrap();
    assert_eq!(cancelled.outcome, IntentOutcome::Cancelled);
    assert_eq!(handle.status().pending_timer_count, 0, "closing tool must immediately retire its stale timer");

    // 7. Graceful shutdown discards an idle uncommitted tool draft (without applying!).
    let draft_open =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    assert!(matches!(draft_open.snapshot.tool, ToolPresentation::Supported { .. }));
    let report = runtime.shutdown(Duration::from_secs(5)).expect("shutdown cleanly discards idle draft");
    assert!(report.discarded_idle_draft);
    assert_eq!(report.final_status.last_completed.feature_count, 1, "idle draft must not auto-apply during shutdown");
    assert_eq!(report.final_status.last_completed.active_tool_epoch, None);
    assert_eq!(report.final_status.active_worker_count, 0);
}

#[test]
fn graceful_shutdown_settles_active_apply_and_timeout_preserves_lock_without_cancelling() {
    let (guard_lock, ws_dir) = shared_process_workspace();
    let _serial = guard_lock.lock().unwrap_or_else(|e| e.into_inner());

    // Part A: Active off-thread Apply settles cleanly during graceful shutdown without progress.cancel().
    {
        let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone());
        cfg.apply_off_thread = Some(Duration::ZERO);
        let runtime = HostedRuntime::start(cfg).unwrap();
        let handle = runtime.handle();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_tx));
        let release_rx = Arc::new(Mutex::new(release_rx));

        let hook_in = Arc::clone(&entered_tx);
        let hook_out = Arc::clone(&release_rx);
        handle
            .submit_owner_probe("hook", move |controller, _| {
                controller.set_apply_hook(Some(Arc::new(move || {
                    if let Ok(tx) = hook_in.lock() {
                        let _ = tx.send(());
                    }
                    if let Ok(rx) = hook_out.lock() {
                        let _ = rx.recv();
                    }
                })));
            })
            .unwrap();

        let opened =
            handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Box");
        };
        let ep = described.instance;
        for (field, expr) in [("length", "20"), ("width", "10"), ("height", "5")] {
            handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: field_node_id(&[], field).unwrap(),
                            instance: ep.clone(),
                            act: Act::Set(ValueData::Expression(expr.into())),
                            phase: Phase::Commit,
                        },
                    },
                })
                .unwrap();
        }
        let ok = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep, act: Act::Activate, phase: Phase::Commit },
                },
            })
            .unwrap();
        assert_eq!(ok.outcome, IntentOutcome::Pending);
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("worker entered");

        // Request shutdown from another thread while worker is blocked, verify admission closes
        // immediately, then release worker so graceful shutdown settles cleanly.
        let handle_for_check = handle.clone();
        let stopper = std::thread::spawn(move || runtime.shutdown(Duration::from_secs(5)));
        assert!(wait_until(Duration::from_secs(2), || handle_for_check.status().phase == LifecyclePhase::Stopping));
        assert!(!handle_for_check.status().admitting);
        assert!(matches!(
            handle_for_check.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::Undo }),
            Err(SubmitError::ShuttingDown { admitted: false })
        ));
        release_tx.send(()).unwrap();
        let report = stopper.join().unwrap().expect("active work must settle during grace period");
        assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
        assert_eq!(report.final_status.last_completed.body_count, 1);
        assert!((report.final_status.last_completed.total_volume_mm3 - 1000.0).abs() < 1e-3);
        assert_eq!(report.final_status.active_worker_count, 0);
    }

    // Part B: Programmatic shutdown timeout preserves runtime ownership, workspace lock, and
    // non-cancelled progress (never asserting rollback!).
    {
        let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone());
        cfg.apply_off_thread = Some(Duration::ZERO);
        let runtime = HostedRuntime::start(cfg).unwrap();
        let handle = runtime.handle();

        // First commit a 20x10x5 Box so we verify last_completed (1000 mm^3) is preserved on timeout.
        let opened =
            handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Box");
        };
        let ep1 = described.instance;
        for (field, expr) in [("length", "20"), ("width", "10"), ("height", "5")] {
            handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: field_node_id(&[], field).unwrap(),
                            instance: ep1.clone(),
                            act: Act::Set(ValueData::Expression(expr.into())),
                            phase: Phase::Commit,
                        },
                    },
                })
                .unwrap();
        }
        let _ = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep1, act: Act::Activate, phase: Phase::Commit },
                },
            })
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            let st = handle.status();
            st.active_operation.is_none() && st.last_completed.body_count == 1
        }));
        let committed_rev = handle.status().last_completed.document_revision;

        // Now block a second Apply (`height=10` edit) across a short 100 ms shutdown grace window.
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_tx));
        let release_rx = Arc::new(Mutex::new(release_rx));

        let hook_in = Arc::clone(&entered_tx);
        let hook_out = Arc::clone(&release_rx);
        handle
            .submit_owner_probe("hook_timeout", move |controller, _| {
                controller.set_apply_hook(Some(Arc::new(move || {
                    if let Ok(tx) = hook_in.lock() {
                        let _ = tx.send(());
                    }
                    if let Ok(rx) = hook_out.lock() {
                        let _ = rx.recv();
                    }
                })));
            })
            .unwrap();

        let edit_open = handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id: 1 } }).unwrap();
        let ToolPresentation::Supported { described: edit_desc, .. } = edit_open.snapshot.tool else {
            panic!("expected Box edit");
        };
        let ep2 = edit_desc.instance;
        handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent {
                        node: field_node_id(&[], "height").unwrap(),
                        instance: ep2.clone(),
                        act: Act::Set(ValueData::Expression("10".into())),
                        phase: Phase::Commit,
                    },
                },
            })
            .unwrap();
        let pending = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep2, act: Act::Activate, phase: Phase::Commit },
                },
            })
            .unwrap();
        assert_eq!(pending.outcome, IntentOutcome::Pending);
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("second apply worker entered");

        // After timeout and subsequent release, the edit must still complete to 2000 mm^3,
        // proving `progress.cancel()` was never signalled and no rollback occurred.
        let timed_out = runtime.shutdown(Duration::from_millis(100)).expect_err("must time out while worker stays blocked");
        assert_eq!(timed_out.status.phase, LifecyclePhase::ShutdownTimedOut);
        assert!(timed_out.status.active_operation.is_some());
        assert_eq!(timed_out.status.last_completed.document_revision, committed_rev, "last completed state preserved");
        assert!(timed_out.summary().contains("not cancelled or rolled back"));
        assert!(!timed_out.status.admitting);

        // Workspace lock MUST still be held while `timed_out` retains the live runtime!
        match HostedWorkspace::acquire(ws_dir) {
            Err(WorkspaceError::AlreadyLocked { .. }) => {}
            other => panic!("workspace lock must remain held on programmatic ShutdownTimedOut, got {:?}", other.err()),
        }

        // Release worker and finish waiting -> proves computation was NOT cancelled/rolled back and
        // completes cleanly to 2000 mm^3, then releases the lock!
        release_tx.send(()).unwrap();
        let report = timed_out.wait_until_stopped(Duration::from_secs(5)).expect("settles cleanly once unblocked");
        assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
        assert!((report.final_status.last_completed.total_volume_mm3 - 2000.0).abs() < 1e-3, "computation was not cancelled/rolled back");
        assert_eq!(report.final_status.active_worker_count, 0);
        let reacquired = HostedWorkspace::acquire(ws_dir).expect("lock released only after worker and owner stopped");
        drop(reacquired);
    }
}

#[test]
fn concurrent_shutdown_supervisor_never_steals_command_or_worker_wakeups() {
    let (guard_lock, ws_dir) = shared_process_workspace();
    let _serial = guard_lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone());
    cfg.apply_off_thread = Some(Duration::ZERO);
    let runtime = HostedRuntime::start(cfg).expect("start hosted runtime");
    let handle = runtime.handle();

    let parked_supervisors = Arc::new(AtomicUsize::new(0));
    let exited_supervisors = Arc::new(AtomicUsize::new(0));

    // Park two concurrent threads inside `runtime.wait_for_shutdown_request()` (matching the CLI
    // supervisor wait path) while repeatedly submitting commands and running asynchronous Apply
    // completions with an idle gap before worker completion.
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let rt_ref = &runtime;
            let parked = Arc::clone(&parked_supervisors);
            let exited = Arc::clone(&exited_supervisors);
            scope.spawn(move || {
                parked.fetch_add(1, Ordering::SeqCst);
                rt_ref.wait_for_shutdown_request();
                exited.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert!(wait_until(Duration::from_secs(2), || parked_supervisors.load(Ordering::SeqCst) == 2));
        std::thread::sleep(Duration::from_millis(30));

        // 1. Repeated synchronous command round trips while supervisors are waiting.
        for _ in 0..15 {
            let opened = handle
                .submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } })
                .expect("OpenTool must not stall with waiting shutdown supervisors");
            let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
                panic!("expected Supported Box");
            };
            let ep = described.instance;
            let set_h = handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: field_node_id(&[], "height").unwrap(),
                            instance: ep.clone(),
                            act: Act::Set(ValueData::Expression("12".into())),
                            phase: Phase::Commit,
                        },
                    },
                })
                .expect("Set field must not stall");
            assert_eq!(set_h.outcome, IntentOutcome::Updated);
            let cancel = handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: NodeId::new("tool_panel/actions/cancel").unwrap(),
                            instance: ep,
                            act: Act::Activate,
                            phase: Phase::Commit,
                        },
                    },
                })
                .expect("Cancel must not stall");
            assert_eq!(cancel.outcome, IntentOutcome::Cancelled);
        }

        // 2. Repeated asynchronous off-thread Apply completions where the owner thread goes idle
        //    before the worker completes and notifies the owner — must settle autonomously without
        //    manual ticks or extra traffic.
        handle
            .submit_owner_probe("install_delay_hook", |controller, _| {
                controller.set_apply_hook(Some(Arc::new(|| {
                    std::thread::sleep(Duration::from_millis(25));
                })));
            })
            .unwrap();

        let opened =
            handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Box");
        };
        let ep = described.instance;
        for (field, expr) in [("length", "20"), ("width", "10"), ("height", "5")] {
            handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: field_node_id(&[], field).unwrap(),
                            instance: ep.clone(),
                            act: Act::Set(ValueData::Expression(expr.into())),
                            phase: Phase::Commit,
                        },
                    },
                })
                .unwrap();
        }
        let pending = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep, act: Act::Activate, phase: Phase::Commit },
                },
            })
            .unwrap();
        assert_eq!(pending.outcome, IntentOutcome::Pending);
        assert!(
            wait_until(Duration::from_secs(5), || {
                let st = handle.status();
                st.active_operation.is_none() && st.last_completed.body_count == 1 && (st.last_completed.total_volume_mm3 - 1000.0).abs() < 1e-3
            }),
            "async Apply create must settle autonomously with concurrent shutdown supervisors; status={:?}",
            handle.status()
        );

        for (height, expected_vol) in [("10", 2000.0), ("5", 1000.0)] {
            let edit = handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::EditFeature { feature_id: 1 } }).unwrap();
            let ToolPresentation::Supported { described: ed, .. } = edit.snapshot.tool else {
                panic!("expected Box edit");
            };
            let ep = ed.instance;
            handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: field_node_id(&[], "height").unwrap(),
                            instance: ep.clone(),
                            act: Act::Set(ValueData::Expression(height.into())),
                            phase: Phase::Commit,
                        },
                    },
                })
                .unwrap();
            let pending = handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: NodeId::new("tool_panel/actions/ok").unwrap(),
                            instance: ep,
                            act: Act::Activate,
                            phase: Phase::Commit,
                        },
                    },
                })
                .unwrap();
            assert_eq!(pending.outcome, IntentOutcome::Pending);
            assert!(
                wait_until(Duration::from_secs(5), || {
                    let st = handle.status();
                    st.active_operation.is_none() && (st.last_completed.total_volume_mm3 - expected_vol).abs() < 1e-3
                }),
                "async Apply edit height={height} must settle autonomously with concurrent supervisors; status={:?}",
                handle.status()
            );
        }

        assert_eq!(exited_supervisors.load(Ordering::SeqCst), 0, "supervisors must stay parked until shutdown is requested");
        handle.request_shutdown();
        assert!(
            wait_until(Duration::from_secs(2), || exited_supervisors.load(Ordering::SeqCst) == 2),
            "request_shutdown must wake all waiting supervisors"
        );
    });

    let report = runtime.shutdown(Duration::from_secs(5)).expect("clean shutdown after supervisor wakeup");
    assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
    assert_eq!(report.final_status.active_worker_count, 0);
}

#[test]
fn hosted_handle_submit_ui_intent_refuses_search_and_catalog_preserving_state() {
    let (guard_lock, ws_dir) = shared_process_workspace();
    let _serial = guard_lock.lock().unwrap_or_else(|e| e.into_inner());

    let runtime =
        HostedRuntime::start(RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone())).expect("start hosted runtime");
    let handle = runtime.handle();

    // Commit a 20x10x5 Box (1000 mm^3), then open a live Box draft so active tool/epoch state exists.
    let opened =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
        panic!("expected Supported Box");
    };
    let ep1 = described.instance;
    for (field, expr) in [("length", "20"), ("width", "10"), ("height", "5")] {
        handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent {
                        node: field_node_id(&[], field).unwrap(),
                        instance: ep1.clone(),
                        act: Act::Set(ValueData::Expression(expr.into())),
                        phase: Phase::Commit,
                    },
                },
            })
            .unwrap();
    }
    let _ = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep1, act: Act::Activate, phase: Phase::Commit },
            },
        })
        .unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        let st = handle.status();
        st.active_operation.is_none() && st.last_completed.body_count == 1
    }));

    let draft_open =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described: draft_desc, .. } = draft_open.snapshot.tool else {
        panic!("expected Box draft");
    };
    let draft_epoch = draft_desc.instance;
    let before = handle.status();

    // Attempt the F2 typed search reproduction (`file.new {}`) and catalog activation via the
    // production `HostedHandle::submit_ui_intent` entry point.
    let refused_intents = [
        Intent {
            node: NodeId::new("search/query").unwrap(),
            instance: InstanceEpoch { module: "search".into(), instance: 0 },
            act: Act::Set(ValueData::Search("file.new {}".into())),
            phase: Phase::Commit,
        },
        Intent {
            node: NodeId::new("search/results/typed:file.new:6136038e52f340ad1b4d1539107e4f1b3d08c816fe0fe987dbf92c5ab211f7d2/run").unwrap(),
            instance: InstanceEpoch { module: "search".into(), instance: 0 },
            act: Act::Activate,
            phase: Phase::Commit,
        },
        Intent {
            node: NodeId::new("catalog/tabs/model/file/file_new").unwrap(),
            instance: InstanceEpoch { module: "catalog".into(), instance: 0 },
            act: Act::Activate,
            phase: Phase::Commit,
        },
        Intent {
            node: NodeId::new("catalog/tabs/model/create/solid_hole").unwrap(),
            instance: InstanceEpoch { module: "catalog".into(), instance: 0 },
            act: Act::Activate,
            phase: Phase::Commit,
        },
    ];
    for intent in refused_intents {
        let res = handle.submit_ui_intent(intent).expect("admission succeeds");
        assert!(res.is_err(), "unsupported desktop module intent must be refused");
    }

    let after = handle.status();
    assert_eq!(after.last_completed.document_id, before.last_completed.document_id);
    assert_eq!(after.last_completed.document_revision, before.last_completed.document_revision);
    assert_eq!(after.last_completed.body_count, 1);
    assert!((after.last_completed.total_volume_mm3 - 1000.0).abs() < 1e-3);
    assert_eq!(after.last_completed.can_undo, before.last_completed.can_undo);
    assert_eq!(after.last_completed.can_redo, before.last_completed.can_redo);
    assert_eq!(after.last_completed.active_tool_epoch, Some(draft_epoch.instance));

    let report = runtime.shutdown(Duration::from_secs(5)).expect("clean shutdown");
    assert!(report.discarded_idle_draft);
}

#[test]
fn worker_panic_after_owner_idle_publishes_failure_reaps_worker_and_allows_clean_shutdown() {
    let (guard_lock, ws_dir) = shared_process_workspace();
    let _serial = guard_lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws_dir.clone());
    cfg.apply_off_thread = Some(Duration::ZERO);
    let runtime = HostedRuntime::start(cfg).expect("start hosted runtime");
    let handle = runtime.handle();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (panic_go_tx, panic_go_rx) = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(entered_tx));
    let panic_go_rx = Arc::new(Mutex::new(panic_go_rx));
    let hook_in = Arc::clone(&entered_tx);
    let hook_go = Arc::clone(&panic_go_rx);
    handle
        .submit_owner_probe("install_panic_hook", move |controller, _| {
            controller.set_apply_hook(Some(Arc::new(move || {
                if let Ok(tx) = hook_in.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = hook_go.lock() {
                    let _ = rx.recv();
                }
                panic!("controlled apply worker panic for F4 regression");
            })));
        })
        .unwrap();

    let opened =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
        panic!("expected Box");
    };
    let ep = described.instance;
    let ok = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent {
                    node: NodeId::new("tool_panel/actions/ok").unwrap(),
                    instance: ep.clone(),
                    act: Act::Activate,
                    phase: Phase::Commit,
                },
            },
        })
        .unwrap();
    assert_eq!(ok.outcome, IntentOutcome::Pending);
    entered_rx.recv_timeout(Duration::from_secs(5)).expect("worker entered panic hook");

    // Wait until the owner has published `BackgroundComputing`, consumed the initial `seen=false`
    // poll, and gone idle with no timers before triggering the worker panic.
    assert!(wait_until(Duration::from_secs(2), || {
        let st = handle.status();
        matches!(st.active_operation, Some(ref op) if op.phase == ActiveOperationPhase::BackgroundComputing) && st.pending_timer_count == 0
    }));
    std::thread::sleep(Duration::from_millis(50));

    // Trigger worker panic and DO NOT send any Tick, HTTP poll, or command.
    panic_go_tx.send(()).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let st = handle.status();
            st.active_operation.is_none() && st.active_worker_count == 0
        }),
        "panicked worker must autonomously publish failure, reap worker, and release admission; status={:?}",
        handle.status()
    );

    let failed = handle.status();
    assert!(
        matches!(
            failed.last_completed.last_outcome,
            Some(IntentOutcome::Refused { code: RefusalCode::ApplyRefused, ref message }) if message.contains("ended without a result")
        ),
        "expected truthful ApplyRefused failure after worker panic; status={failed:?}"
    );
    assert!(failed.worker_completions_processed >= 1);
    assert_eq!(failed.last_completed.body_count, 0);

    // Admission must be open again (Cancel on the still-open Box succeeds, not Busy).
    let cancelled = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node: NodeId::new("tool_panel/actions/cancel").unwrap(), instance: ep, act: Act::Activate, phase: Phase::Commit },
            },
        })
        .expect("admission must be released after worker panic");
    assert_eq!(cancelled.outcome, IntentOutcome::Cancelled);

    let report = runtime.shutdown(Duration::from_secs(5)).expect("clean shutdown after worker panic");
    assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
    assert_eq!(report.final_status.active_worker_count, 0);
    #[cfg(target_os = "linux")]
    assert!(
        wait_until(Duration::from_secs(2), || lingering_serve_threads().is_empty()),
        "lingering serve/worker threads after worker panic shutdown: {:?}",
        lingering_serve_threads()
    );
}

// ---------------------------------------------------------------------------
// 4. Child-process tests for Unix signal shutdown, timeout exit=1, and
//    second-signal immediate termination (so test process never retains
//    uncontrollable threads)
// ---------------------------------------------------------------------------

#[cfg(unix)]
const CHILD_MODE_ENV: &str = "SOLIDCRAFT_SERVE_TEST_CHILD_MODE";
#[cfg(unix)]
const CHILD_WS_ENV: &str = "SOLIDCRAFT_SERVE_TEST_CHILD_WS";

#[cfg(unix)]
#[test]
fn signal_child_helper() {
    use std::io::Write as _;
    let Ok(mode) = std::env::var(CHILD_MODE_ENV) else { return };
    let ws = PathBuf::from(std::env::var(CHILD_WS_ENV).unwrap());

    if mode == "repeat-threads" {
        // Isolated single-process check for bounded worker/owner/signal thread lifetimes across
        // repeated startup -> off-thread Box Apply -> clean shutdown cycles (warm-up + 5 cycles).
        let mut baseline_after_warmup: Option<usize> = None;
        for cycle in 0..6usize {
            let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws.clone());
            cfg.apply_off_thread = Some(Duration::ZERO);
            let mut runtime = HostedRuntime::start(cfg).expect("cycle start");
            let sig_handle = runtime.handle();
            let guard = SignalGuard::install(move || sig_handle.request_shutdown()).expect("install signals");
            runtime.attach_signals(guard);
            let handle = runtime.handle();

            let opened = handle
                .submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } })
                .expect("open box");
            let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
                panic!("expected Supported Box");
            };
            let ep = described.instance;
            let ok = handle
                .submit_action(ProofIntentRequest {
                    snapshot_id: None,
                    action: ProofAction::UiIntent {
                        intent: Intent {
                            node: NodeId::new("tool_panel/actions/ok").unwrap(),
                            instance: ep,
                            act: Act::Activate,
                            phase: Phase::Commit,
                        },
                    },
                })
                .expect("apply box");
            assert_eq!(ok.outcome, IntentOutcome::Pending);
            assert!(
                wait_until(Duration::from_secs(5), || {
                    let st = handle.status();
                    st.active_operation.is_none() && st.last_completed.body_count == 1
                }),
                "cycle {cycle}: off-thread apply did not settle"
            );
            let report = runtime.shutdown(Duration::from_secs(5)).expect("cycle shutdown");
            assert_eq!(report.final_status.phase, LifecyclePhase::Stopped);
            assert_eq!(report.final_status.active_worker_count, 0);
            assert!(report.workers_reaped >= 1, "cycle {cycle}: expected >= 1 reaped apply worker");

            #[cfg(target_os = "linux")]
            {
                assert!(
                    wait_until(Duration::from_secs(2), || lingering_serve_threads().is_empty()),
                    "cycle {cycle}: lingering threads {:?}",
                    lingering_serve_threads()
                );
                let count = current_process_thread_count().expect("read /proc/self/status Threads");
                if let Some(base) = baseline_after_warmup {
                    assert!(
                        count <= base,
                        "cycle {cycle}: total OS thread count grew after warm-up (baseline={base}, now={count}, names={:?})",
                        current_process_thread_names()
                    );
                } else {
                    baseline_after_warmup = Some(count);
                }
            }
        }
        println!("CHILD_REPEAT_OK baseline={:?}", baseline_after_warmup);
        let _ = std::io::stdout().flush();
        return;
    }

    if mode == "drop-timeout" {
        // Isolated child verifying F3: dropping `ShutdownTimedOut` while an Apply worker remains
        // blocked MUST keep the workspace exclusively locked until the worker and owner actually
        // terminate.
        let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws);
        cfg.apply_off_thread = Some(Duration::ZERO);
        let runtime = HostedRuntime::start(cfg).expect("child runtime start");
        let handle = runtime.handle();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Arc::new(Mutex::new(entered_tx));
        let release_rx = Arc::new(Mutex::new(release_rx));
        handle
            .submit_owner_probe("block_drop_timeout", move |controller, _| {
                controller.set_apply_hook(Some(Arc::new(move || {
                    if let Ok(tx) = entered_tx.lock() {
                        let _ = tx.send(());
                    }
                    if let Ok(rx) = release_rx.lock() {
                        let _ = rx.recv();
                    }
                })));
            })
            .unwrap();

        let opened =
            handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
        let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
            panic!("expected Box");
        };
        let ep = described.instance;
        let _ = handle
            .submit_action(ProofIntentRequest {
                snapshot_id: None,
                action: ProofAction::UiIntent {
                    intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep, act: Act::Activate, phase: Phase::Commit },
                },
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("worker entered block");

        let timed_out = runtime.shutdown(Duration::from_millis(80)).expect_err("must time out while worker blocked");
        // Explicitly DROP `ShutdownTimedOut` (and its `HostedRuntime`) while worker stays blocked!
        drop(timed_out);
        println!("CHILD_DROPPED_TIMED_OUT");
        let _ = std::io::stdout().flush();

        let mut stdin = BufReader::new(std::io::stdin());
        let mut cmd = String::new();
        let _ = stdin.read_line(&mut cmd);
        release_tx.send(()).unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || handle.status().phase == LifecyclePhase::Stopped),
            "owner must settle once worker unblocks; status={:?}",
            handle.status()
        );
        println!("CHILD_WORK_SETTLED");
        let _ = std::io::stdout().flush();

        cmd.clear();
        let _ = stdin.read_line(&mut cmd);
        return;
    }

    let mut cfg = RuntimeConfig::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), ws);
    cfg.apply_off_thread = Some(Duration::ZERO);
    cfg.shutdown_grace = if mode == "timeout" { Duration::from_millis(120) } else { Duration::from_secs(30) };
    let mut runtime = HostedRuntime::start(cfg).unwrap();
    let handle = runtime.handle();
    let sig_handle = handle.clone();
    let guard = SignalGuard::install(move || sig_handle.request_shutdown()).unwrap();
    runtime.attach_signals(guard);

    // Block an off-thread Apply worker forever so we deterministically test timeout exit=1 and
    // second-signal forced termination without flaky timing.
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (_hold_tx, hold_rx) = mpsc::channel::<()>();
    let entered_tx = Arc::new(Mutex::new(entered_tx));
    let hold_rx = Arc::new(Mutex::new(hold_rx));
    handle
        .submit_owner_probe("block_forever", move |controller, _| {
            controller.set_apply_hook(Some(Arc::new(move || {
                if let Ok(tx) = entered_tx.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = hold_rx.lock() {
                    let _ = rx.recv();
                }
            })));
        })
        .unwrap();

    let opened =
        handle.submit_action(ProofIntentRequest { snapshot_id: None, action: ProofAction::OpenTool { command: "solid.box".into() } }).unwrap();
    let ToolPresentation::Supported { described, .. } = opened.snapshot.tool else {
        panic!("expected Box");
    };
    let ep = described.instance;
    let _ = handle
        .submit_action(ProofIntentRequest {
            snapshot_id: None,
            action: ProofAction::UiIntent {
                intent: Intent { node: NodeId::new("tool_panel/actions/ok").unwrap(), instance: ep, act: Act::Activate, phase: Phase::Commit },
            },
        })
        .unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    println!("CHILD_READY {}", runtime.bound_addr());
    let _ = std::io::stdout().flush();

    runtime.wait_for_shutdown_request();
    println!("CHILD_STOPPING");
    let _ = std::io::stdout().flush();

    let grace = if mode == "timeout" { Duration::from_millis(120) } else { Duration::from_secs(30) };
    match runtime.shutdown(grace) {
        Ok(_) => std::process::exit(0),
        Err(timed_out) => {
            println!("CHILD_TIMEOUT {}", timed_out.summary());
            let _ = std::io::stdout().flush();
            std::mem::forget(timed_out);
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    let raw = i32::try_from(pid).unwrap();
    let pid = rustix::process::Pid::from_raw(raw).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
}

#[cfg(unix)]
#[test]
fn child_process_shutdown_timeout_exits_nonzero_truthfully_and_releases_lock() {
    let base = temp_dir("child-timeout");
    let ws = base.join("ws");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "serve::tests::signal_child_helper", "--test-threads=1", "--nocapture"])
        .env(CHILD_MODE_ENV, "timeout")
        .env(CHILD_WS_ENV, &ws)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_ready = false;
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("CHILD_READY ") {
            saw_ready = true;
            break;
        }
        line.clear();
    }
    assert!(saw_ready, "child did not reach ready state");

    // Workspace is locked while child runs.
    assert!(matches!(HostedWorkspace::acquire(&ws), Err(WorkspaceError::AlreadyLocked { .. })));

    send_sigterm(child.id());

    let mut rest = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        rest.push_str(&line);
        line.clear();
    }
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1), "shutdown timeout with unsettled active work must exit 1; output={rest}");
    assert!(rest.contains("CHILD_TIMEOUT"), "expected truthful timeout report; output={rest}");
    assert!(rest.contains("not cancelled or rolled back"), "must not claim rollback; output={rest}");

    // OS released lock upon child exit; workspace can be reacquired immediately.
    let reacquired = HostedWorkspace::acquire(&ws).expect("lock released after timed-out child exited");
    drop(reacquired);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn child_process_second_sigterm_forces_immediate_termination_and_releases_lock() {
    use std::os::unix::process::ExitStatusExt;

    let base = temp_dir("child-second-sig");
    let ws = base.join("ws");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "serve::tests::signal_child_helper", "--test-threads=1", "--nocapture"])
        .env(CHILD_MODE_ENV, "second-signal")
        .env(CHILD_WS_ENV, &ws)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_ready = false;
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("CHILD_READY ") {
            saw_ready = true;
            break;
        }
        line.clear();
    }
    assert!(saw_ready, "child did not reach ready state");

    // First SIGTERM initiates graceful stopping (30s grace window).
    send_sigterm(child.id());
    let mut saw_stopping = false;
    line.clear();
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("CHILD_STOPPING") {
            saw_stopping = true;
            break;
        }
        line.clear();
    }
    assert!(saw_stopping, "first SIGTERM must initiate stopping");

    // Second SIGTERM immediately terminates with default SIGTERM disposition (no 30s wait).
    let t0 = Instant::now();
    send_sigterm(child.id());
    let status = child.wait().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "second SIGTERM must terminate promptly");
    assert_eq!(status.signal(), Some(signal_hook::consts::SIGTERM), "expected immediate SIGTERM termination, got {status:?}");

    // OS released lock immediately on signal termination.
    let reacquired = HostedWorkspace::acquire(&ws).expect("lock released after second-signal termination");
    drop(reacquired);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn child_process_repeated_startup_shutdown_keeps_threads_bounded() {
    let base = temp_dir("child-repeat-threads");
    let ws = base.join("ws");

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "serve::tests::signal_child_helper", "--test-threads=1", "--nocapture"])
        .env(CHILD_MODE_ENV, "repeat-threads")
        .env(CHILD_WS_ENV, &ws)
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "repeat-threads child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("CHILD_REPEAT_OK"), "missing repeat confirmation:\n{stdout}");

    let reacquired = HostedWorkspace::acquire(&ws).expect("workspace lock released after repeated cycles");
    drop(reacquired);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn child_process_dropping_timed_out_runtime_keeps_workspace_locked_until_work_ends() {
    use std::io::Write as _;

    let base = temp_dir("child-drop-timeout");
    let ws = base.join("ws");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "serve::tests::signal_child_helper", "--test-threads=1", "--nocapture"])
        .env(CHILD_MODE_ENV, "drop-timeout")
        .env(CHILD_WS_ENV, &ws)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_dropped = false;
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("CHILD_DROPPED_TIMED_OUT") {
            saw_dropped = true;
            break;
        }
        line.clear();
    }
    assert!(saw_dropped, "child did not drop ShutdownTimedOut");

    // Cross-process contention MUST persist even though the child dropped `ShutdownTimedOut`!
    match HostedWorkspace::acquire(&ws) {
        Err(WorkspaceError::AlreadyLocked { .. }) => {}
        other => panic!("workspace lock must remain held after dropping ShutdownTimedOut while worker runs; got {:?}", other.err()),
    }

    // Release the blocked worker in the child and verify the lock becomes available as soon as
    // the original work and owner actually terminate (even while the child process stays alive).
    writeln!(stdin, "RELEASE").unwrap();
    stdin.flush().unwrap();

    let mut saw_settled = false;
    line.clear();
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("CHILD_WORK_SETTLED") {
            saw_settled = true;
            break;
        }
        line.clear();
    }
    assert!(saw_settled, "child owner did not settle after worker release");

    let reacquired = HostedWorkspace::acquire(&ws).expect("lock must release once live work and owner actually terminate");
    drop(reacquired);

    writeln!(stdin, "EXIT").unwrap();
    let _ = stdin.flush();
    assert!(child.wait().unwrap().success(), "drop-timeout child should exit cleanly");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn http_credential_preserves_identity_and_refuses_unsafe_files() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::auth::BearerToken;

    let dir = temp_dir("http-token");
    let ws = HostedWorkspace::acquire(&dir).unwrap();
    let path = ws.server_dir().join("credential");
    assert!(matches!(BearerToken::load(&path, false), Err(e) if e.kind() == std::io::ErrorKind::NotFound));
    let created = BearerToken::load(&path, true).unwrap();
    let bytes = fs::read_to_string(&path).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let auth = format!("Bearer {}", bytes.trim_end());
    assert!(created.matches(auth.as_bytes()));
    let existing = BearerToken::load(&path, true).unwrap();
    assert!(existing.matches(auth.as_bytes()));
    assert!(!existing.matches(format!("{auth} ").as_bytes()));
    assert!(!existing.matches(b"Basic deliberately-not-a-token"));
    assert!(fs::read_to_string(&path).unwrap() == bytes);

    let explicit = ws.server_dir().join("explicit");
    fs::write(&explicit, bytes.as_bytes()).unwrap();
    fs::set_permissions(&explicit, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(BearerToken::load(&explicit, false), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied));
    fs::set_permissions(&explicit, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(BearerToken::load(&explicit, false).unwrap().matches(auth.as_bytes()));

    let link = ws.server_dir().join("link");
    symlink(&path, &link).unwrap();
    assert!(BearerToken::load(&link, true).is_err());
    let dangling = ws.server_dir().join("dangling");
    let missing = ws.server_dir().join("missing");
    symlink(&missing, &dangling).unwrap();
    assert!(BearerToken::load(&dangling, true).is_err());
    assert!(!missing.exists());

    let oversized = ws.server_dir().join("oversized");
    let invalid = "a".repeat(4_096);
    fs::write(&oversized, &invalid).unwrap();
    fs::set_permissions(&oversized, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(BearerToken::load(&oversized, true), Err(e) if e.kind() == std::io::ErrorKind::InvalidData));
    assert!(fs::read_to_string(&oversized).unwrap() == invalid);

    drop(ws);
    fs::remove_dir_all(dir).unwrap();
}

/// Optional helper verifying the real `solidcraft` executable when `SOLIDCRAFT_SERVE_SMOKE_BIN` is
/// supplied by the verification runner (headless startup, lock contention, env isolation, SIGTERM).
#[cfg(unix)]
#[test]
fn headless_solidcraft_binary_smoke_when_binary_provided() {
    let Ok(bin) = std::env::var("SOLIDCRAFT_SERVE_SMOKE_BIN") else { return };
    run_headless_binary_smoke(Path::new(&bin));
}

#[cfg(unix)]
fn run_headless_binary_smoke(bin: &Path) {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let base = temp_dir("binary-smoke");
    let ws = base.join("workspace");
    let poisoned_settings = base.join("poisoned-settings");
    let poisoned_recovery = base.join("poisoned-recovery");
    let poisoned_import_cache = base.join("poisoned-import-cache");
    fs::create_dir_all(&poisoned_settings).unwrap();
    fs::create_dir_all(&poisoned_recovery).unwrap();
    fs::create_dir_all(&poisoned_import_cache).unwrap();

    // 1. `--serve --help` and `--serve --version` exit 0 without creating the workspace.
    let help_out = Command::new(bin).args(["--serve", "--help"]).env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").output().unwrap();
    assert!(help_out.status.success(), "help failed: {help_out:?}");
    assert!(String::from_utf8_lossy(&help_out.stdout).contains("--workspace"));
    assert!(!ws.exists());

    let ver_out = Command::new(bin).args(["--serve", "--version"]).env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").output().unwrap();
    assert!(ver_out.status.success(), "version failed: {ver_out:?}");
    assert!(String::from_utf8_lossy(&ver_out.stdout).contains("solidcraft "));

    // 2. Conflicting mode flags and stray `--listen`/`--workspace` fail clearly.
    for bad in [
        &["--serve", "--sample", "--workspace", "/tmp/unused"][..],
        &["--cli", "--serve"][..],
        &["--listen", "127.0.0.1:0"][..],
        &["--serve", "--workspace", "/tmp/unused", "--listen", "localhost:8080"][..],
        &["--serve", "--workspace", "/tmp/unused", "--listen", "0.0.0.0:8080"][..],
    ] {
        let out = Command::new(bin).args(bad).env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").output().unwrap();
        assert!(!out.status.success(), "expected failure for {bad:?}");
    }

    // 3. Existing `--cli` dispatch stays intact.
    let cli_out = Command::new(bin).args(["--cli", "commands", "solid.box"]).env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").output().unwrap();
    assert!(cli_out.status.success(), "--cli dispatch failed: {cli_out:?}");
    assert!(String::from_utf8_lossy(&cli_out.stdout).contains("solid.box"));

    // 4. Headless `solidcraft --serve` starts with no DISPLAY/WAYLAND_DISPLAY and poisoned desktop env vars.
    let mut server = Command::new(bin)
        .args(["--serve", "--workspace"])
        .arg(&ws)
        .args(["--listen", "127.0.0.1:0"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_RUNTIME_DIR")
        .env("SOLIDCRAFT_SETTINGS_DIR", &poisoned_settings)
        .env("SOLIDCRAFT_CONTROL_PORT", "19999")
        .env("SOLIDCRAFT_SAFE_MODE", "1")
        .env("SOLIDCRAFT_RECOVERY_DIR", &poisoned_recovery)
        .env("SOLIDCRAFT_FORMS_PROTOTYPE", "1")
        .env("SOLIDCRAFT_IMPORT_CACHE_DIR", &poisoned_import_cache)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = server.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut ready_lines = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        let trimmed = line.trim().to_owned();
        ready_lines.push(trimmed.clone());
        line.clear();
        if trimmed.starts_with("persistence=") {
            break;
        }
    }
    let joined = ready_lines.join("\n");
    assert!(joined.contains("solidcraft serve ready"), "missing ready header:\n{joined}");
    assert!(joined.contains("http=authenticated"), "must report authenticated HTTP:\n{joined}");
    assert!(joined.contains("persistence=in_memory_only"), "must report in-memory persistence:\n{joined}");
    let listen_line = ready_lines.iter().find_map(|l| l.strip_prefix("listen=")).expect("missing listen=<addr>");
    let bound: SocketAddr = listen_line.parse().expect("valid bound SocketAddr");
    assert!(bound.ip().is_loopback() && bound.port() > 0, "expected assigned loopback port, got {bound}");

    let token_path = ws.join(SERVER_META_DIR).join(super::auth::TOKEN_FILE_NAME);
    let token = fs::read_to_string(&token_path).unwrap();
    assert!(!joined.contains(token.trim_end()), "readiness must never expose the credential");
    let mut socket = TcpStream::connect_timeout(&bound, Duration::from_secs(3)).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write!(&mut socket, "GET /api/v1/state HTTP/1.1\r\nHost: {bound}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n", token.trim_end())
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP response with a body");
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let head: solidcraft_remote_protocol::wire::StateHead = serde_json::from_str(body).unwrap();
    let startup_epoch = ready_lines.iter().find_map(|line| line.strip_prefix("server_epoch=")).unwrap();
    assert_eq!(head.server_epoch, startup_epoch);
    assert!(!head.document_id.is_empty() && head.snapshot.is_none() && !head.persistence.recovery_available);
    assert!(!response.contains(token.trim_end()), "HTTP response must never expose the credential");

    // Verify poisoned desktop/ambient directories stayed completely empty.
    assert_eq!(fs::read_dir(&poisoned_settings).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&poisoned_recovery).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&poisoned_import_cache).unwrap().count(), 0);

    // 5. Second `solidcraft --serve` on the same workspace (direct and via symlink alias) fails clearly.
    let ws_alias = base.join("ws-alias");
    std::os::unix::fs::symlink(&ws, &ws_alias).unwrap();
    for contended in [&ws, &ws_alias] {
        let contender = Command::new(bin)
            .args(["--serve", "--workspace"])
            .arg(contended)
            .args(["--listen", "127.0.0.1:0"])
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        assert!(!contender.status.success(), "second server on locked workspace ({}) must fail", contended.display());
        let contender_err = String::from_utf8_lossy(&contender.stderr);
        assert!(contender_err.contains("already owned"), "expected clear lock contention error, got: {contender_err}");
    }

    // 6. First SIGTERM shuts down cleanly with exit code 0 and releases the lock.
    send_sigterm(server.id());
    let exit_status = server.wait().unwrap();
    assert!(exit_status.success(), "expected clean SIGTERM exit 0, got {exit_status:?}");
    assert!(ws.join(SERVER_META_DIR).join(LOCK_FILE_NAME).is_file(), "lock file remains in place");

    // 7. A fresh process using a relative `--workspace` path immediately reacquires the workspace,
    //    and SIGKILL releases the OS lock so a third process starts cleanly without stale-lock cleanup.
    let mut server2 = Command::new(bin)
        .current_dir(&base)
        .args(["--serve", "--workspace", "./workspace", "--listen", "127.0.0.1:0"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout2 = server2.stdout.take().unwrap();
    let mut reader2 = BufReader::new(stdout2);
    let mut line2 = String::new();
    let mut ready2 = false;
    while reader2.read_line(&mut line2).unwrap() > 0 {
        if line2.contains("persistence=") {
            ready2 = true;
            break;
        }
        line2.clear();
    }
    assert!(ready2, "second process did not start after lock release");
    assert!(fs::read_to_string(&token_path).unwrap() == token, "restart must retain the workspace credential");
    server2.kill().unwrap();
    let _ = server2.wait();

    let mut server3 = Command::new(bin)
        .args(["--serve", "--workspace"])
        .arg(&ws)
        .args(["--listen", "127.0.0.1:0"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout3 = server3.stdout.take().unwrap();
    let mut reader3 = BufReader::new(stdout3);
    let mut line3 = String::new();
    let mut ready3 = false;
    while reader3.read_line(&mut line3).unwrap() > 0 {
        if line3.contains("persistence=") {
            ready3 = true;
            break;
        }
        line3.clear();
    }
    assert!(ready3, "third process did not reacquire lock after SIGKILL");
    send_sigterm(server3.id());
    assert!(server3.wait().unwrap().success());

    let _ = fs::remove_dir_all(&base);
}
