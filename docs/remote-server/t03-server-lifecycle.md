# M1 / T03 — Native Server Startup & Hosted Controller Lifecycle Report

- **Ticket:** [CanLikeTo/solidcraft#4](https://github.com/CanLikeTo/solidcraft/issues/4) (`[M1/T03] Add native server startup and a hosted controller lifecycle`)
- **Canonical contract:** [CanLikeTo/solidcraft#1](https://github.com/CanLikeTo/solidcraft/issues/1) (D01, D02, D03, C03, C08, C09, C10)
- **Base revision:** [`d36a4694b02d26eef7ce01db5fb7ec0445601f0c`](https://github.com/CanLikeTo/solidcraft/commit/d36a4694b02d26eef7ce01db5fb7ec0445601f0c) (`origin/t02-box-boundary`, Gate G0 accepted in [#3 comment 7738130185](https://github.com/CanLikeTo/solidcraft/issues/3#issuecomment-7738130185))
- **Branch:** `t03-server-lifecycle` (commit SHA pinned in the [#4 handoff comment](https://github.com/CanLikeTo/solidcraft/issues/4))
- **Milestone Status:** **T03 lifecycle foundation verified (awaiting reviewer acceptance)** — CLI mode dispatch & conflict checks, private workspace creation/validation/confinement & exclusive OS lock, loopback `TcpListener` retention & handoff boundary for T04, single-owner hosted controller loop with non-blocking cached status, single-operation admission (`Busy` / `admitted: false`), tracked worker completion & bounded `WakeAfter` timer scheduling, and monotonic graceful shutdown + timeout + second-signal handling all verified on both native `aarch64` and **executed** Linux `x86_64` binaries under QEMU `linux/amd64` emulation (emulation explicitly disclosed; zero performance claims drawn from emulated runs). HTTP transport, authentication, and routes remain owned by T04; persistence/recovery remains in-memory only until T11.

---

## 1. Implementation Summary

| Concern | Location | What was implemented |
|---|---|---|
| Startup CLI dispatch & conflict validation (`D01`) | `apps/solidcraft/src/serve/cli.rs`, `apps/solidcraft/src/lib.rs` | `classify_launch` runs before `gpu_probe`, `invoked_as_cli()`, and `watchdog::supervise()` while preserving `solidcraft-cli`, `--cli` (incl. MCP), `--gpu-probe`, `--open-url`, valued desktop flags (e.g. `--theme-file --serve`), and filenames after `--` (`-- --serve`). Rejects `--cli`, `--gpu-probe`, `--sample`, `--control`, `--safe-mode`, `--new-instance`, `--read-only`, `--theme-file`, `--view`, `--open-url`, `--crash-log`, `--debug`, `--max-file-size`, and positional files with `--serve`; rejects stray `--listen`/`--workspace` without `--serve`. Allows `--serve --help`/`-h` and `--serve --version`/`-V` before disk/socket/controller initialization. Parses numeric loopback `SocketAddr` only (`127.0.0.1:8080` default; IPv4 loopback, `[::1]:PORT`, and port `0` accepted; rejects hostnames including `localhost`, wildcards, and non-loopback IPs without DNS). |
| Private workspace, confinement & exclusive lock (`C08`) | `apps/solidcraft/src/serve/workspace.rs`, `crates/engine/src/cmd/file.rs` | Resolves relative `--workspace` once without changing process CWD; creates missing root privately (`0700` on Unix); validates existing root for directory type, effective-user ownership (`geteuid`), and strict `0700` privacy without altering permissions. Canonicalizes root so symlink aliases contend on the same lock, while rejecting symlink redirection for `.solidcraft-server/`, `.solidcraft-server/lock` (`O_NOFOLLOW`, `0600`, read-write without truncation), and `.solidcraft-server/import-cache/` (`0700`, prepared only after acquiring the lock). Uses nonblocking exclusive `File::try_lock()` held for the entire runtime lifetime and left in place on shutdown (no unlink/recreate race or PID-age stealing). Builds strict `vfs::PathScope::new_strict([root]).with_follow_open_design(false)` and reserves `.solidcraft-server/` as internal-only. Pins `import_cache_dir` before store/controller initialization via fallible `try_use_import_cache_dir`, rejecting in-process switches to a different cache root. |
| Single-owner hosted controller runtime, cached status & T04 handoff (`D02`, `D03`, `C03`, `C10`) | `apps/solidcraft/src/serve/lifecycle.rs`, `apps/solidcraft/src/serve/mod.rs` | `HostedRuntime` owns workspace lock, retained `std::net::TcpListener` (`take_listener()` hands the bound socket directly to T04 with zero close-and-rebind race), optional `SignalGuard`, and a single `"solidcraft-hosted-owner"` thread (explicit 16 MiB stack; `SolveApp` boxed inside `HostedController`). Initializes only minimal explicit native tables (`init_hosted_native_tables`), ignoring desktop env vars (`SOLIDCRAFT_SETTINGS_DIR`, `SOLIDCRAFT_CONTROL_PORT`, `SOLIDCRAFT_SAFE_MODE`, `SOLIDCRAFT_RECOVERY_DIR`, `SOLIDCRAFT_FORMS_PROTOTYPE`, `SOLIDCRAFT_IMPORT_CACHE_DIR`) without mutating process env, while allowing `RUST_LOG` for stderr diagnostics. Publishes immutable `Arc<HostedStatus>` snapshots via `RwLock` so `HostedHandle::status()` never blocks on the owner thread or runs meshing/controller code, clearly separating `last_completed` from `active_operation` (`OwnerRunning` / `BackgroundComputing`). Enforces single-operation admission (`SubmitError::Busy { admitted: false, .. }` — no edit backlog). Reports CLI readiness only after lock, bind, owner init, initial status publication, and signal installation succeed, truthfully advertising `http=unavailable` and `persistence=in_memory_only`. Leaves `crates/remote-protocol/` unchanged. |
| Tracked workers, VFS propagation & bounded `WakeAfter` timers (`D03`, `C03`) | `crates/ui-egui/src/dialogs.rs`, `crates/ui-egui/src/feature_edit.rs`, `crates/ui-egui/src/lib.rs`, `crates/ui-egui/src/hosted.rs`, `apps/solidcraft/src/serve/lifecycle.rs` | Tracks `JoinHandle<()>` on `"apply"` (`Applying`) and `"feature edit"` (`PendingFeatureEdit`) workers (8 MiB stack on all native targets), propagates `vfs::ThreadContext::current()` into workers, fires `HostedWakeFn` on completion, reaps finished workers deterministically, and prevents `Applying::Drop` from cancelling in hosted mode (`cancel_on_drop: false` in hosted, preserved `true` on desktop). Extracted headless `step_pending_feature_edit` shared by desktop and hosted paths. Buffered already-ready worker results during `Applying::finished()`'s first observation (`has_ready_or_unseen()`) so ready completions always trigger a follow-up owner step without manual `Tick` or HTTP polling. Wired `ui-intent::Effect::WakeAfter { ms }` into a bounded coalescing `TimerQueue` (`MAX_SCHEDULED_TIMERS = 64`, zero per-timer threads) with immediate stale tool-instance and module-instance timer retirement. |
| Graceful shutdown, timeout & second-signal handling (`C03`, `C08`) | `apps/solidcraft/src/serve/signals.rs`, `apps/solidcraft/src/serve/lifecycle.rs`, `apps/solidcraft/src/serve/mod.rs` | Separate `SignalGuard` (never reusing `system_quit.rs`'s recovery message): first `SIGINT`/`SIGTERM` immediately stops admission, publishes `LifecyclePhase::Stopping`, settles admitted work without calling `progress.cancel()` (`cancel_running_operation: false`), discards idle uncommitted drafts via Cancel (never auto-applying), joins workers/owner/signal thread, and releases workspace lock last (CLI exit `0`). Supervised by an external monotonic deadline (default 10 s, injectable in tests). On timeout, reports unsettled work truthfully preserving `last_completed` without claiming cancellation/rollback/persistence/recovery; CLI exits `1` (retaining lock until exit), and programmatic `ShutdownTimedOut` retains `HostedRuntime` + workspace lock ownership until actually stopped. Second `SIGINT`/`SIGTERM` invokes OS default immediate termination. |

---

## 2. Verification Environment

| Property | Observed Value |
|---|---|
| Host OS / Arch / Page size | Arch Linux `aarch64`, 16 KiB kernel page size (`getconf PAGESIZE` = `16384`) |
| Pinned toolchain (in container) | `rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`, `rustfmt 1.10.0-stable (58cf8f9c35 2026-10-13)`, `clippy 0.1.99 (58cf8f9c35 2026-10-13)` |
| Native ARM64 container | `solidcraft-remote-dev:arm64` (`sha256:0aadf103ac0d672c0f80de35563eb97c5add0331697d44636273833c68b2cb59`, `arm64/linux`) |
| ARM64 → x86-64 cross-builder | `solidcraft-remote-cross:arm64` (`sha256:a118442fc67f8fd11bb0b11ba3dc003c760512476ff17bd71648a2f243cea391`, `arm64/linux`) |
| Linux x86-64 execution runtime | `solidcraft-remote-runtime:amd64` (`sha256:8139b317ef06a883ec74ca7bfc1157f836c12bc970e6bb98ba42b49054801b50`, `amd64/linux`, QEMU user-mode emulation on ARM64 host, `uname -m` = `x86_64`, `getconf PAGESIZE` = `4096`) |

### Emulation disclosure

- All `x86_64-unknown-linux-gnu` binaries (`solidcraft`, `solidcraft` lib test binary, `solidcraft-ui-egui` lib test binary, `scenarios` binary) were cross-compiled with pinned Rust `1.99.1` inside `solidcraft-remote-cross:arm64` (architecture-separated target cache `solidcraft-target-amd64`), verified as `ELF 64-bit LSB pie executable, x86-64`, and **executed** inside `solidcraft-remote-runtime:amd64` (`--platform linux/amd64`, `uname -m == x86_64`, QEMU user-mode functional emulation).
- **No performance conclusions are drawn from the QEMU-emulated `x86_64` runs.**

### Executed `x86_64` Binary Identities

| Binary | ELF BuildID (`sha1`) | SHA-256 |
|---|---|---|
| `solidcraft` (`target/x86_64-unknown-linux-gnu/ci/solidcraft`) | `cf785565917a4d87c0f50c5a71f71f926c26485b` | `4d8bd584ebe69c5345d1c524e76f6c2384e1e87d1a9a3a8d2bc25dafa01e4207` |
| `solidcraft` lib tests (`solidcraft-50956d1fefcf1ff4`) | `5895c66d0a2f3f6e928eb183647586ca0b46ff1f` | `a03bfb83821285594847879641899abfc68688179147b8b82db1199c577067d5` |
| `solidcraft-ui-egui` lib tests (`solidcraft_ui_egui-43de83d428464b1c`) | `de1fa6951828a199edac1c69798b7f62931706b0` | `a2acf0fe30a53dd6a4d8074d2702d768b61d18d946d604106598be2cb59a0061` |
| `scenarios` (`scenarios-d42e1d5329390c15`) | `6986f4b37c2f28056534c1fab5e3256302c839ec` | `5ab1474db0eec1cc58bf114f1bd002a9e655547c45be04cb91e1bd7b8d2b88ae` |

---

## 3. Executed Verification Results

### 3.1 Repository & Static Gates (`solidcraft-remote-dev:arm64`)

| Check | Result | Observed output summary |
|---|---|---|
| `cargo xtask fmt --check` | **PASS** | `$ rustfmt --check (389 files in 16 runs)` |
| `cargo xtask layers` | **PASS** | `OK: 74 crates, no layering or solidcore seam violations.` |
| `cargo xtask ui-containers` | **PASS** | `ui-containers: all outer hosts use the shared API` |
| `cargo xtask ui-modules` | **PASS** | `ui-modules: toolkit-free modules, 191 in-situ surfaces` |
| `cargo xtask package-includes` | **PASS** | Exit 0 |
| `cargo xtask lists` | **PASS** | Exit 0 |
| `cargo xtask skills` | **PASS** | Exit 0 |
| `cargo xtask licences --check` | **PASS** | Exit 0 (zero new external crates; `rustix` already in workspace, Unix-only) |
| `cargo xtask mesh-decisions` | **PASS** | Exit 0 |
| `cargo xtask app-geometry` | **PASS** | Exit 0 |
| `cargo xtask maths-copies` | **PASS** | Exit 0 |
| `cargo xtask ui-text-ids` | **PASS** | Exit 0 |
| `cargo xtask shared` | **PASS** | `shared: 24 shared crate(s) build and test on their own` |
| `cargo xtask wasm` | **PASS** | `wasm: solidcraft-remote-web wasm32-unknown-unknown closure verified engine-free (D02)`; `wasm: 61 crates build for wasm32-unknown-unknown` |
| `cargo clippy --profile ci --all-targets -p solidcraft-engine -p solidcraft-ui-egui -p solidcraft -- -D warnings` | **PASS** | Zero warnings/errors |
| `cargo clippy --profile ci --target wasm32-unknown-unknown -p solidcraft-remote-protocol -p solidcraft-remote-web -- -D warnings` | **PASS** | Zero warnings/errors |

### 3.2 Native Lifecycle, Worker, Signal, Binary Smoke & Shared Box Tests (`aarch64` AND executed `x86_64` via QEMU)

Full verbatim `x86_64` logs:
- [`evidence/t03/x86_64-verification-log.txt`](./evidence/t03/x86_64-verification-log.txt)
- [`evidence/t03/x86_64-headless-smoke.txt`](./evidence/t03/x86_64-headless-smoke.txt)

| Suite / Test | Coverage | `aarch64` | `x86_64` (QEMU emulated) |
|---|---|---|---|
| `serve::tests::cli_preserves_desktop_cli_mcp_gpu_probe_and_positional_dispatch` | Preserves `solidcraft-cli`, `--cli` (incl. MCP), `--gpu-probe`, `--open-url`, `--theme-file --serve`, `-- --serve` | **PASS** | **PASS** |
| `serve::tests::cli_parses_serve_defaults_loopback_and_help_version` | `--serve --workspace`, `--listen` default `127.0.0.1:8080`, `127.0.0.1:0`, `[::1]:0`, `--help`/`-h`, `--version`/`-V` | **PASS** | **PASS** |
| `serve::tests::cli_rejects_conflicts_stray_flags_non_loopback_and_hostnames` | All listed conflicting desktop/CLI/GPU flags, `--debug`, `--max-file-size`, positionals, stray `--listen`/`--workspace`, `localhost`, wildcards, non-loopback IPs | **PASS** | **PASS** |
| `serve::tests::workspace_creates_privately_confines_scope_and_enforces_exclusive_lock` | `0700` root/`.solidcraft-server`/`import-cache`, `0600` lock, no CWD change, strict `PathScope` (`follow_open_design: false`), reserved `.solidcraft-server`, lock contention direct + symlink alias, lock file retained on release, immediate reacquisition | **PASS** | **PASS** |
| `serve::tests::workspace_rejects_unprivate_dir_and_internal_symlinks_without_modifying_permissions` | `0755` dir rejected without `chmod`, file/broken symlink rejected, `.solidcraft-server` and `lock` symlinks rejected | **PASS** | **PASS** |
| `serve::tests::hosted_runtime_end_to_end_lifecycle_status_workers_timers_shutdown_and_repeat` | 4× repeat start/shutdown fresh `server_epoch` + `take_listener()` + zero lingering serve/worker/render threads, bind conflict failure, in-process cache-root conflict failure, non-blocking cached status + `Busy` refusal during long synchronous owner op, autonomous off-thread `Applying` completion without `Tick`/HTTP poll, coalesced `WakeAfter` timer firing autonomously, stale tool-instance timer retirement on Cancel, idle draft discarded on shutdown (not auto-applied) | **PASS** | **PASS** |
| `serve::tests::graceful_shutdown_settles_active_apply_and_timeout_preserves_lock_without_cancelling` | Active off-thread Apply settles cleanly during graceful shutdown with admission closed; programmatic timeout retains `HostedRuntime` + workspace lock, preserves `last_completed`, never signals `progress.cancel()` / rollback, and later completes to `2,000.0 mm³` before releasing lock | **PASS** | **PASS** |
| `serve::tests::child_process_shutdown_timeout_exits_nonzero_truthfully_and_releases_lock` | Child-process `SIGTERM` with blocked worker expires grace window, prints truthful timeout summary (`not cancelled or rolled back`), exits `1`, OS releases lock | **PASS** | **PASS** |
| `serve::tests::child_process_second_sigterm_forces_immediate_termination_and_releases_lock` | First `SIGTERM` starts stopping, second `SIGTERM` terminates immediately with OS `SIGTERM` signal disposition and releases lock | **PASS** | **PASS** |
| `serve::tests::child_process_repeated_startup_shutdown_keeps_threads_bounded` | Isolated child runs warm-up + 5× (`HostedRuntime::start` + `SignalGuard` + off-thread Box `Applying` + clean `shutdown`): 0 lingering serve/worker/render threads and flat OS `Threads:` count across cycles | **PASS** | **PASS** |
| `serve::tests::headless_solidcraft_binary_smoke_when_binary_provided` (with real `solidcraft` binary) | Real headless binary `--serve --help`/`--version`, conflicts, `--cli`, headless `--serve` with unset `DISPLAY`/`WAYLAND_DISPLAY`/`XDG_RUNTIME_DIR` and poisoned `SOLIDCRAFT_*` env vars, readiness output (`http=unavailable`, `persistence=in_memory_only`), direct + symlink lock contention, clean `SIGTERM` exit `0`, relative-path reacquisition, `SIGKILL` lock recovery | **PASS** | **PASS** |
| Existing `startup::tests`, `system_quit::tests`, `single_instance::tests` (62 tests, run in parallel with `serve::tests` = 74 total) | Desktop startup, single-instance IPC, and desktop `system_quit` unaffected | **PASS (74/74)** | **PASS (74/74)** |
| `solidcraft-ui-egui` lib tests (`hosted::tests` incl. 2 new worker/VFS/feature-edit tests, desktop Box regression, 4 `apply_off_thread_tests` guards) + `SOLIDCRAFT_FORMS_PROTOTYPE=1` isolation | Hosted `"apply"` VFS propagation + wake + non-cancel, headless `PendingFeatureEdit` worker settlement & reaping, shared desktop Box & off-thread apply lifecycle preserved | **PASS (16/16 + 1/1)** | **PASS (16/16 + 1/1)** |
| `scenarios`: `s38_view_anim_no_jump`, `s01_box_fillet_hole_shell` | Existing desktop Box open/cancel and sketch-to-solid scenarios | **PASS (2/2)** | **PASS (2/2)** |
| Direct live `x86_64` `solidcraft --serve` headless smoke transcript | Executed `ELF 64-bit x86-64` binary (`cf785565...`): `--help`/`--version`, 7 error cases, `--cli`, headless IPv4 `127.0.0.1:0` launch, `0700`/`0600` perms, poisoned env dirs empty, direct + symlink lock contention, `RUST_LOG=info` `SIGTERM` exit `0`, `[::1]:0` reacquisition | — | **PASS** ([`x86_64-headless-smoke.txt`](./evidence/t03/x86_64-headless-smoke.txt)) |

### 3.3 Notable `x86_64` Finding Resolved During Verification

- Initial `x86_64` execution of `HostedRuntime::start` hit `SIGSEGV` inside `SolveApp` construction on the spawned owner thread because Rust's 2 MiB default child-thread stack overflows on `x86_64` under the `ci` profile.
- Fixed structurally without relying on `RUST_MIN_STACK`: boxed `SolveApp` inside `HostedController` (`crates/ui-egui/src/hosted.rs`) and set explicit thread stacks (`16 MiB` on `"solidcraft-hosted-owner"`, `8 MiB` on `"apply"` and `"feature edit"` workers on all native targets). Subsequent `x86_64` execution under default OS stack limits passed all 74 `solidcraft` tests, 16 `solidcraft-ui-egui` tests, 2 scenarios, and the live headless binary smoke cleanly.

---

## 4. Explicit Limitations & Handoff to T04 / Later Milestones

- **No HTTP transport or authentication yet (T04):** T03 binds and retains the loopback `std::net::TcpListener` (`HostedRuntime::take_listener()`) and exposes `HostedHandle` (`status()`, `submit_action()`, `submit_ui_intent()`, `request_shutdown()`), while truthfully reporting `http=unavailable`. T04 attaches the authenticated HTTP server, routes, Host/Origin/Bearer checks, and transport limits without closing/rebinding the port.
- **No wire protocol changes in T03:** `crates/remote-protocol/` is unchanged from Gate G0. T04/T08 own the production HTTP envelopes, sequence ledger, retry/idempotency records, and writer lease.
- **In-memory session only (T11):** Document state is strictly in-memory with `recovery_available: false` and no ambient autosave or recovery discovery. Clean shutdown reports process shutdown only and never claims unsaved edits were saved.
- **Single workspace root per process:** Because `crates/engine`'s `IMPORT_CACHE_DIR` uses a process-wide `OnceLock`, `HostedRuntime::start` pins the workspace import cache once and rejects attempts to switch to a different workspace cache root inside the same process (`ServeError::ImportCacheConflict`).
- **Narrow G0 modelling allowlist preserved:** The T02 pre-dispatch allowlist (`solid.box` create / `FeatureKind::Box` edit) remains in place; broader R1/R2 modelling workflows and scene/picking transport belong to T05–T16.
