//! Native server startup, workspace locking, hosted controller lifecycle and authenticated HTTP.

mod auth;
pub mod cli;
mod http;
pub mod lifecycle;
pub mod signals;
#[cfg(test)]
mod tests;
pub mod workspace;

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use log::{LevelFilter, Log, Metadata, Record};
use solidcraft_remote_protocol::wire::{Counter, Lifecycle, PersistenceState, StateHead};

use auth::{BearerToken, TOKEN_FILE_NAME};
use cli::{ServeArgs, ServeInfo};
use http::HttpServer;
use lifecycle::{DEFAULT_SHUTDOWN_GRACE, HostedRuntime, HostedStatus, LifecyclePhase, RuntimeConfig};
use signals::SignalGuard;

struct ServeStderrLogger {
    level: LevelFilter,
}

impl Log for ServeStderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // Never forward HTTP/parser dependency traces, which may contain request metadata.
        metadata.level() <= self.level && metadata.target().starts_with("solidcraft")
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            let _ = writeln!(std::io::stderr().lock(), "[{} {}] {}", record.level().as_str().to_ascii_lowercase(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Enable stderr diagnostics strictly from `RUST_LOG`, without touching desktop log folders or
/// ambient user settings.
fn init_rust_log_from_env() {
    let Some(level) = std::env::var("RUST_LOG").ok().and_then(|v| v.trim().parse::<LevelFilter>().ok()) else {
        return;
    };
    if log::set_logger(Box::leak(Box::new(ServeStderrLogger { level }))).is_ok() {
        log::set_max_level(level);
    }
}

/// Print serve-mode `--help` or `--version` without initializing workspace, listener, or controller.
pub fn run_info(info: ServeInfo) {
    let mut out = std::io::stdout().lock();
    match info {
        ServeInfo::Help => {
            let _ = writeln!(out, "{}", cli::SERVE_USAGE);
        }
        ServeInfo::Version => {
            let _ = writeln!(out, "solidcraft {}", env!("CARGO_PKG_VERSION"));
        }
    }
    let _ = out.flush();
}

fn state_head(status: &HostedStatus) -> StateHead {
    StateHead {
        server_epoch: status.server_epoch.clone(),
        document_id: status.last_completed.document_id.clone(),
        document_revision: Counter(status.last_completed.document_revision),
        snapshot: None, // Only T05-published, immutable wire snapshots may be referenced here.
        lifecycle: match status.phase {
            LifecyclePhase::Starting => Lifecycle::Starting,
            LifecyclePhase::Ready => Lifecycle::Ready,
            LifecyclePhase::Stopping | LifecyclePhase::ShutdownTimedOut => Lifecycle::Stopping,
            LifecyclePhase::Stopped => Lifecycle::Stopped,
        },
        persistence: PersistenceState {
            dirty: status.persistence.has_unsaved_changes,
            saved_revision: status.persistence.saved_revision.map(Counter),
            recovery_available: status.persistence.recovery_available,
        },
    }
}

fn start_server(args: ServeArgs) -> io::Result<(HostedRuntime, HttpServer, PathBuf)> {
    let config = RuntimeConfig::new(args.listen, args.workspace);
    let mut runtime = HostedRuntime::start(config).map_err(io::Error::other)?;
    let signal_handle = runtime.handle();
    let signals = SignalGuard::install(move || signal_handle.request_shutdown())
        .map_err(|error| io::Error::other(format!("could not install serve signal handler: {error}")))?;
    runtime.attach_signals(signals);

    let create_token = args.token_file.is_none();
    let token_path = args.token_file.unwrap_or_else(|| runtime.workspace_lock_path().with_file_name(TOKEN_FILE_NAME));
    let token = BearerToken::load(&token_path, create_token).map_err(|error| io::Error::new(error.kind(), format!("HTTP token file: {error}")))?;
    let listener = runtime.take_listener().ok_or_else(|| io::Error::other("missing loopback HTTP listener"))?;
    let reader = runtime.handle();
    let failure = runtime.handle();
    let http = HttpServer::start(listener, token, move || state_head(&reader.status()), move || failure.request_shutdown())?;
    Ok((runtime, http, token_path))
}

/// Execute `solidcraft --serve` end-to-end and return the process exit code.
pub fn run_cli(args: ServeArgs) -> ExitCode {
    init_rust_log_from_env();

    let (runtime, http, token_path) = match start_server(args) {
        Ok(started) => started,
        Err(err) => {
            solidcraft_engine::note!("error: could not start serve mode: {err}");
            return ExitCode::FAILURE;
        }
    };

    // HTTP, auth, the owner and signal handling must all be ready before announcing the listener.
    let status = runtime.status();
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "solidcraft serve ready");
        let _ = writeln!(out, "server_epoch={}", status.server_epoch);
        let _ = writeln!(out, "listen={}", status.bound_addr);
        let _ = writeln!(out, "workspace={}", runtime.workspace_root().display());
        let _ = writeln!(out, "http=authenticated");
        let _ = writeln!(out, "token_file={token_path:?}");
        let _ = writeln!(out, "persistence=in_memory_only");
        let _ = out.flush();
    }

    runtime.wait_for_shutdown_request();
    let http_result = http.stop();
    if let Err(err) = &http_result {
        solidcraft_engine::note!("error: serve HTTP stopped: {err}");
    }

    match runtime.shutdown(DEFAULT_SHUTDOWN_GRACE) {
        Ok(report) => {
            log::info!(
                "serve: shutdown complete (server_epoch={}, revision={}, discarded_idle_draft={}, workers_reaped={}, persistence=in_memory_only)",
                report.server_epoch,
                report.final_status.last_completed.document_revision,
                report.discarded_idle_draft,
                report.workers_reaped,
            );
            if http_result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Err(timed_out) => {
            solidcraft_engine::note!("error: {}", timed_out.summary());
            // Keep `timed_out` (and its workspace lock) alive right up to process exit rather than
            // releasing the lock while an unsettled worker is still running.
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::mem::forget(timed_out);
            std::process::exit(1)
        }
    }
}
