//! Startup mode selection, `--serve` argument parsing, and conflict validation (D01 / M1/T03).
//!
//! Runs before GPU probing, CLI delegation, watchdog supervision, single-instance handoff, or
//! desktop window setup so conflicting mode flags fail clearly while preserving existing desktop,
//! positional-file, `--cli`, and MCP dispatch boundaries.

use std::ffi::{OsStr, OsString};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;

/// Default loopback bind address when `--serve` omits `--listen`.
pub const DEFAULT_LISTEN_ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));

/// Validated startup configuration for `solidcraft --serve`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServeArgs {
    /// Loopback numeric address to bind (port `0` allowed for ephemeral test binding).
    pub listen: SocketAddr,
    /// User-supplied workspace path (absolute or relative; resolved and validated at startup).
    pub workspace: PathBuf,
}

/// Informational exit requested in `--serve` mode before touching filesystem or sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeInfo {
    Help,
    Version,
}

/// Top-level execution mode decided from `argv` before any desktop, watchdog, or CLI side effects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    /// Existing `--gpu-probe` child process hook.
    GpuProbe,
    /// Existing `solidcraft-cli` / `--cli` dispatch (including MCP modes).
    Cli,
    /// Existing desktop application launch (including positional files and `--open-url`).
    Desktop,
    /// Native headless server startup with validated arguments.
    Serve(ServeArgs),
    /// `--serve --help` / `--serve --version` (exits cleanly without workspace/socket init).
    ServeInfo(ServeInfo),
}

/// Serve-mode usage text printed for `solidcraft --serve --help`.
pub const SERVE_USAGE: &str = "\
usage: solidcraft --serve --workspace DIR [--listen ADDR] [--help] [--version]

Starts SolidCraft in headless native server mode (M1/T03 lifecycle foundation).

options:
  --serve                 Run the headless hosted native controller instead of the desktop window
  --workspace DIR         Required private workspace directory (created privately if absent)
  --listen ADDR           Loopback numeric IP:PORT to bind (default: 127.0.0.1:8080; supports [::1]:PORT and port 0)
  -h, --help              Show this help text and exit
  -V, --version           Show the SolidCraft version and exit

notes:
  - Only numeric loopback addresses are accepted (hostnames, wildcards, and non-loopback IPs are rejected).
  - HTTP transport and authentication are not yet enabled in this milestone (owned by T04).
  - Document state is in-memory only; autosave and recovery are unavailable in this milestone (owned by T11).
  - Set RUST_LOG=error|warn|info|debug|trace for stderr diagnostics.";

fn is_cli_binary_name(program: &OsStr) -> bool {
    std::path::Path::new(program).file_stem().is_some_and(|stem| stem.eq_ignore_ascii_case("solidcraft-cli"))
}

fn is_serve_flag_token(arg: &OsStr) -> bool {
    let Some(text) = arg.to_str() else {
        return false;
    };
    text == "--serve" || text == "--listen" || text.starts_with("--listen=") || text == "--workspace" || text.starts_with("--workspace=")
}

fn desktop_flag_takes_value(flag: &str) -> bool {
    matches!(flag, "--control" | "--theme-file" | "--max-file-size" | "--view" | "--open-url")
}

fn cli_global_flag_takes_value(flag: &str) -> bool {
    matches!(flag, "--max-file-size" | "--kernel" | "--kernel-route" | "--plugin-limits" | "--plugins-dir")
}

fn cli_global_flag_no_value(flag: &str) -> bool {
    matches!(flag, "--debug" | "--keep-plugin-approvals" | "--help" | "-h" | "--version" | "-V")
        || flag.starts_with("--max-file-size=")
        || flag.starts_with("--kernel=")
        || flag.starts_with("--kernel-route=")
        || flag.starts_with("--certify=")
}

/// Parse a numeric loopback `SocketAddr` without performing DNS resolution.
pub fn parse_loopback_listen(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--listen requires a numeric loopback IP:PORT address (for example 127.0.0.1:8080 or [::1]:8080)".into());
    }
    let addr: SocketAddr = trimmed.parse().map_err(|_| {
        format!(
            "invalid --listen address `{raw}`: expected a numeric loopback IP:PORT (for example 127.0.0.1:8080 or [::1]:8080); hostnames including `localhost` are rejected"
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(format!("refusing non-loopback --listen address `{addr}`: server mode binds only to loopback addresses (127.0.0.0/8 or ::1)"));
    }
    Ok(addr)
}

/// Classify `argv` into an execution mode before GPU-probe, CLI, watchdog, or desktop startup.
///
/// Preserves existing `solidcraft-cli`, `--cli` (including MCP), `--gpu-probe`, `--open-url`,
/// desktop flags, and positional files (including filenames after `--`) while rejecting conflicting
/// mode flags and stray `--listen`/`--workspace` flags in the native option namespace.
pub fn classify_launch(program: Option<&OsStr>, args: &[OsString]) -> Result<LaunchMode, String> {
    // 1. Invoked directly under the CLI binary name (`solidcraft-cli` / `solidcraft-cli.exe`):
    //    always keep existing CLI dispatch untouched.
    if program.is_some_and(is_cli_binary_name) {
        return Ok(LaunchMode::Cli);
    }

    // 2. Explicit `--gpu-probe` child hook at argv[1]: reject conflicting serve flags before
    //    allowing `gpu_probe::child` to run.
    if args.first().is_some_and(|a| a == crate::gpu_probe::ARG) {
        for arg in args.iter().skip(1) {
            if is_serve_flag_token(arg) {
                let flag = arg.to_string_lossy();
                return Err(format!("conflicting mode flags: `{}` cannot be combined with `{flag}`", crate::gpu_probe::ARG));
            }
        }
        return Ok(LaunchMode::GpuProbe);
    }

    // 3. Explicit `--cli` launcher mode at argv[1]: validate top-level flags before the first CLI
    //    subcommand or `--` so `solidcraft --cli --serve` fails clearly, while preserving valid
    //    CLI/MCP invocations and filenames after subcommands or `--`.
    if args.first().is_some_and(|a| a == "--cli") {
        let mut i = 1usize;
        while i < args.len() {
            let Some(arg) = args.get(i) else { break };
            let Some(text) = arg.to_str() else {
                // Hand non-UTF-8 arguments to `solidcraft-cli`, which reports its own error.
                return Ok(LaunchMode::Cli);
            };
            if text == "--" {
                break;
            }
            if is_serve_flag_token(arg) {
                return Err(format!("conflicting mode flags: `--cli` cannot be combined with `{text}`"));
            }
            if cli_global_flag_takes_value(text) {
                i = i.saturating_add(2);
                continue;
            }
            if cli_global_flag_no_value(text) {
                i = i.saturating_add(1);
                continue;
            }
            // Reached the CLI subcommand (e.g. `run`, `mcp`, `commands`, ...) or an unknown CLI
            // option: preserve CLI argument boundaries and delegate to `solidcraft-cli`.
            break;
        }
        return Ok(LaunchMode::Cli);
    }

    // 4. Scan the native option namespace respecting valued desktop options and `--` so neither
    //    option values (e.g. `--theme-file --serve`) nor filenames after `--` (`-- --serve`) are
    //    misidentified as serve-mode flags.
    let mut saw_serve = false;
    let mut stray_serve_option: Option<&'static str> = None;
    let mut i = 0usize;
    while i < args.len() {
        let Some(arg) = args.get(i) else { break };
        if let Some(text) = arg.to_str() {
            if text == "--" {
                break;
            }
            if text == "--serve" {
                saw_serve = true;
                i = i.saturating_add(1);
                continue;
            }
            if text == "--listen" || text.starts_with("--listen=") {
                if stray_serve_option.is_none() {
                    stray_serve_option = Some("--listen");
                }
                i = i.saturating_add(if text == "--listen" { 2 } else { 1 });
                continue;
            }
            if text == "--workspace" || text.starts_with("--workspace=") {
                if stray_serve_option.is_none() {
                    stray_serve_option = Some("--workspace");
                }
                i = i.saturating_add(if text == "--workspace" { 2 } else { 1 });
                continue;
            }
            if desktop_flag_takes_value(text) {
                i = i.saturating_add(2);
                continue;
            }
        }
        i = i.saturating_add(1);
    }

    if !saw_serve {
        if let Some(flag) = stray_serve_option {
            return Err(format!("`{flag}` requires `--serve`"));
        }
        return Ok(LaunchMode::Desktop);
    }

    parse_serve_args(args)
}

fn parse_serve_args(args: &[OsString]) -> Result<LaunchMode, String> {
    let mut listen: Option<SocketAddr> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut info: Option<ServeInfo> = None;
    let mut i = 0usize;

    while i < args.len() {
        let Some(raw) = args.get(i) else { break };
        let Some(text) = raw.to_str() else {
            return Err("invalid non-UTF-8 argument in `--serve` mode".into());
        };

        match text {
            "--serve" => {
                i = i.saturating_add(1);
            }
            "--help" | "-h" => {
                info = Some(ServeInfo::Help);
                i = i.saturating_add(1);
            }
            "--version" | "-V" => {
                if info.is_none() {
                    info = Some(ServeInfo::Version);
                }
                i = i.saturating_add(1);
            }
            "--listen" => {
                let Some(val) = args.get(i.saturating_add(1)) else {
                    return Err("`--listen` requires a loopback IP:PORT value".into());
                };
                let Some(val_str) = val.to_str() else {
                    return Err("`--listen` value must be valid UTF-8".into());
                };
                if listen.is_some() {
                    return Err("`--listen` may be specified only once".into());
                }
                listen = Some(parse_loopback_listen(val_str)?);
                i = i.saturating_add(2);
            }
            s if s.starts_with("--listen=") => {
                let val_str = s.strip_prefix("--listen=").unwrap_or_default();
                if listen.is_some() {
                    return Err("`--listen` may be specified only once".into());
                }
                listen = Some(parse_loopback_listen(val_str)?);
                i = i.saturating_add(1);
            }
            "--workspace" => {
                let Some(val) = args.get(i.saturating_add(1)) else {
                    return Err("`--workspace` requires a directory path".into());
                };
                if val.is_empty() {
                    return Err("`--workspace` path must not be empty".into());
                }
                if workspace.is_some() {
                    return Err("`--workspace` may be specified only once".into());
                }
                workspace = Some(PathBuf::from(val));
                i = i.saturating_add(2);
            }
            s if s.starts_with("--workspace=") => {
                let val = s.strip_prefix("--workspace=").unwrap_or_default();
                if val.is_empty() {
                    return Err("`--workspace` path must not be empty".into());
                }
                if workspace.is_some() {
                    return Err("`--workspace` may be specified only once".into());
                }
                workspace = Some(PathBuf::from(val));
                i = i.saturating_add(1);
            }
            "--cli" | "--gpu-probe" | "--sample" | "--control" | "--safe-mode" | "--new-instance" | "--read-only" | "--theme-file" | "--view"
            | "--open-url" | "--crash-log" => {
                return Err(format!("conflicting mode flags: `{text}` cannot be combined with `--serve`"));
            }
            "--debug" | "--max-file-size" => {
                return Err(format!("`{text}` is not supported in `--serve` mode"));
            }
            s if s.starts_with("--max-file-size=") => {
                return Err("`--max-file-size` is not supported in `--serve` mode".into());
            }
            s if s.starts_with("--control=") || s.starts_with("--theme-file=") || s.starts_with("--view=") || s.starts_with("--open-url=") => {
                let flag = s.split('=').next().unwrap_or(s);
                return Err(format!("conflicting mode flags: `{flag}` cannot be combined with `--serve`"));
            }
            "--" => {
                if args.len() > i.saturating_add(1) {
                    return Err("positional file arguments are not allowed in `--serve` mode".into());
                }
                i = i.saturating_add(1);
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option `{s}` in `--serve` mode"));
            }
            other => {
                return Err(format!("positional file argument `{other}` is not allowed in `--serve` mode"));
            }
        }
    }

    if let Some(serve_info) = info {
        return Ok(LaunchMode::ServeInfo(serve_info));
    }

    let Some(workspace) = workspace else {
        return Err("`--serve` requires `--workspace DIR`".into());
    };

    Ok(LaunchMode::Serve(ServeArgs { listen: listen.unwrap_or(DEFAULT_LISTEN_ADDR), workspace }))
}
