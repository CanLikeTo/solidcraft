//! Native server mode startup, workspace locking, hosted controller owner lifecycle, and
//! graceful shutdown (D01, D02, D03, C03, C08 / M1/T03).
//!
//! Server transport lives here at the app layer; T04 will attach the authenticated HTTP server to
//! the bound listener and [`HostedHandle`] exposed by [`HostedRuntime`].

pub mod cli;
pub mod lifecycle;
pub mod signals;
#[cfg(test)]
mod tests;
pub mod workspace;

use std::io::Write as _;
use std::process::ExitCode;

use log::{LevelFilter, Log, Metadata, Record};

use cli::{ServeArgs, ServeInfo};
use lifecycle::{DEFAULT_SHUTDOWN_GRACE, HostedRuntime, RuntimeConfig};
use signals::SignalGuard;

struct ServeStderrLogger {
    level: LevelFilter,
}

impl Log for ServeStderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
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

/// Execute `solidcraft --serve` end-to-end and return the process exit code.
pub fn run_cli(args: ServeArgs) -> ExitCode {
    init_rust_log_from_env();

    let config = RuntimeConfig::new(args.listen, args.workspace);
    let mut runtime = match HostedRuntime::start(config) {
        Ok(runtime) => runtime,
        Err(err) => {
            solidcraft_engine::note!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let signal_handle = runtime.handle();
    match SignalGuard::install(move || signal_handle.request_shutdown()) {
        Ok(guard) => runtime.attach_signals(guard),
        Err(err) => {
            solidcraft_engine::note!("error: could not install serve signal handler: {err}");
            let _ = runtime.shutdown(DEFAULT_SHUTDOWN_GRACE);
            return ExitCode::FAILURE;
        }
    }

    // Report readiness ONLY after workspace lock, loopback listener bind, owner initialization,
    // initial cached status publication, and signal installation have all succeeded.
    let status = runtime.status();
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "solidcraft serve ready");
        let _ = writeln!(out, "server_epoch={}", status.server_epoch);
        let _ = writeln!(out, "listen={}", status.bound_addr);
        let _ = writeln!(out, "workspace={}", runtime.workspace_root().display());
        let _ = writeln!(out, "http=unavailable (M1/T03 lifecycle foundation; HTTP transport arrives in T04)");
        let _ = writeln!(out, "persistence=in_memory_only (recovery unavailable at M1/T03)");
        let _ = out.flush();
    }

    runtime.wait_for_shutdown_request();

    match runtime.shutdown(DEFAULT_SHUTDOWN_GRACE) {
        Ok(report) => {
            log::info!(
                "serve: shutdown complete (server_epoch={}, revision={}, discarded_idle_draft={}, workers_reaped={}, persistence=in_memory_only)",
                report.server_epoch,
                report.final_status.last_completed.document_revision,
                report.discarded_idle_draft,
                report.workers_reaped,
            );
            ExitCode::SUCCESS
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
