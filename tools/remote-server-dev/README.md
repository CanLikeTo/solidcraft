# Remote Server Verification Containers

Provides the pinned SolidCraft toolchain (`rust 1.99.1`, `rustfmt`, `clippy`,
`wasm32-unknown-unknown`, `trunk 0.21.14`, `wasm-bindgen 0.2.129`) and headless
Chromium with Mesa software graphics for M0/T02 proof verification.

## Images

1. **`Dockerfile`** (`solidcraft-remote-dev:<arch>`) — Native development,
   WASM bundling, `xtask` gates, and Chromium CDP proof container. Use on
   `linux/arm64` or `linux/amd64` native hosts.
2. **`Dockerfile.cross-amd64`** (`solidcraft-remote-cross:arm64`) — Extends
   `solidcraft-remote-dev:arm64` with `x86_64-unknown-linux-gnu` target and
   GNU cross-toolchain so an ARM64 host (including 16 KiB-page ARM64 Linux
   kernels where `x86_64` `rustc` cannot run under QEMU user-mode) can compile
   genuine `x86_64-unknown-linux-gnu` ELF test binaries natively.
3. **`Dockerfile.amd64-runtime`** (`solidcraft-remote-runtime:amd64`) —
   Minimal `linux/amd64` `debian:bookworm-slim` runtime (without `systemd`) for
   executing the compiled `x86_64-unknown-linux-gnu` binaries under QEMU
   `linux/amd64` functional emulation or on a native `x86_64` machine.

## Build images

```sh
# Native ARM64 development + WASM + Chromium image
docker build --platform linux/arm64 \
  -f tools/remote-server-dev/Dockerfile \
  -t solidcraft-remote-dev:arm64 \
  tools/remote-server-dev

# Native x86-64 development + WASM + Chromium image (on x86-64 hosts)
docker build --platform linux/amd64 \
  -f tools/remote-server-dev/Dockerfile \
  -t solidcraft-remote-dev:amd64 \
  tools/remote-server-dev

# ARM64 -> x86-64 cross-builder + minimal linux/amd64 execution runtime
# (fallback for functional x86-64 execution on 16 KiB-page ARM64 hosts)
docker build \
  -f tools/remote-server-dev/Dockerfile.cross-amd64 \
  -t solidcraft-remote-cross:arm64 \
  tools/remote-server-dev

docker build --platform linux/amd64 \
  -f tools/remote-server-dev/Dockerfile.amd64-runtime \
  -t solidcraft-remote-runtime:amd64 \
  tools/remote-server-dev
```

## Run commands with architecture-separated caches

Use distinct target volumes (`solidcraft-target-arm64` vs
`solidcraft-target-amd64`) so build artefacts are never shared across
architectures or toolchains. When running against a git worktree, mount the
backing `.git` directory read-only at the same path so worktree metadata
resolves cleanly.

```sh
# ARM64 WASM build + live loopback HTTP / Chromium CDP proof
docker run --rm --shm-size=1g \
  -v "$PWD:/workspace" \
  -v /home/rael/solidcraft/.git:/home/rael/solidcraft/.git:ro \
  -v solidcraft-cargo-registry:/usr/local/cargo/registry \
  -v solidcraft-cargo-git:/usr/local/cargo/git \
  -v solidcraft-target-arm64:/workspace/target \
  -w /workspace \
  solidcraft-remote-dev:arm64 \
  bash -c 'cd /workspace/apps/solidcraft-remote-web && trunk build --cargo-profile ci --public-url ./'

docker run --rm --shm-size=1g \
  -v "$PWD:/workspace" \
  -v /home/rael/solidcraft/.git:/home/rael/solidcraft/.git:ro \
  -v solidcraft-cargo-registry:/usr/local/cargo/registry \
  -v solidcraft-cargo-git:/usr/local/cargo/git \
  -v solidcraft-target-arm64:/workspace/target \
  -w /workspace \
  solidcraft-remote-dev:arm64 \
  cargo run --profile ci -p solidcraft-ui-egui --example remote_box_proof -- \
    --site dist/remote-web --out-dir docs/remote-server/evidence/t02

# Cross-compile x86_64 test binaries on ARM64 and record exact executable paths
# from Cargo's JSON build messages (never glob `deps/solidcraft_ui_egui-*`, which
# also matches `.d` files and stale cached artefacts).
docker run --rm \
  -v "$PWD:/workspace" \
  -v /home/rael/solidcraft/.git:/home/rael/solidcraft/.git:ro \
  -v solidcraft-cargo-registry:/usr/local/cargo/registry \
  -v solidcraft-cargo-git:/usr/local/cargo/git \
  -v solidcraft-target-amd64:/workspace/target \
  -w /workspace \
  solidcraft-remote-cross:arm64 \
  bash -c '
    set -euo pipefail
    cargo test --no-run --message-format=json --profile ci --target x86_64-unknown-linux-gnu \
      -p solidcraft-remote-protocol -p solidcraft-remote-web \
      -p solidcraft-ui-egui --lib --test scenarios \
    | python3 -c "
import json, shlex, sys
mapping = {
    (\"solidcraft_remote_protocol\", \"lib\"): \"PROTO_BIN\",
    (\"solidcraft_remote_web\", \"lib\"): \"WEB_BIN\",
    (\"solidcraft_ui_egui\", \"lib\"): \"UI_BIN\",
    (\"scenarios\", \"test\"): \"SCEN_BIN\",
}
found = {}
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get(\"reason\") == \"compiler-artifact\" and msg.get(\"executable\"):
        t = msg[\"target\"]
        for kind in t[\"kind\"]:
            var = mapping.get((t[\"name\"], kind))
            if var:
                found[var] = msg[\"executable\"]
missing = [v for v in mapping.values() if v not in found]
if missing:
    raise SystemExit(f\"missing expected test executables: {missing}\")
with open(\"/workspace/target/x86_64-test-bins.env\", \"w\") as f:
    for var in [\"PROTO_BIN\", \"WEB_BIN\", \"UI_BIN\", \"SCEN_BIN\"]:
        line = f\"{var}={shlex.quote(found[var])}\"
        f.write(line + \"\n\")
        print(line)
"
  '

# Execute the exact x86_64 ELF test binaries inside the linux/amd64 runtime container
docker run --rm --platform linux/amd64 \
  -v "$PWD:/workspace" \
  -v solidcraft-target-amd64:/workspace/target:ro \
  -w /workspace \
  solidcraft-remote-runtime:amd64 \
  bash -c '
    set -euo pipefail
    uname -m
    source /workspace/target/x86_64-test-bins.env
    file "$PROTO_BIN" "$WEB_BIN" "$UI_BIN" "$SCEN_BIN"
    "$PROTO_BIN"
    "$WEB_BIN"
    "$UI_BIN" \
      hosted::tests \
      desktop_box_dialog_apply_edit_cancel_and_history_preserve_analytic_results \
      apply_off_thread_tests::cancel_while_computing_applies_nothing \
      apply_off_thread_tests::ok_computes_off_the_window_thread_saying_so_then_applies \
      apply_off_thread_tests::ok_computing_off_the_window_thread_does_not_apply_in_the_frame_it_starts \
      apply_off_thread_tests::changed_document_rejects_a_completed_result
    SOLIDCRAFT_FORMS_PROTOTYPE=1 "$UI_BIN" \
      hosted::tests::hosted_constructor_avoids_render_worker_and_ambient_forms_env
    "$SCEN_BIN" s38_view_anim_no_jump s01_box_fillet_hole_shell
  '

# M1/T03: Cross-compile the x86_64 `solidcraft` binary + serve/lifecycle/scenario
# test binaries and execute them inside `solidcraft-remote-runtime:amd64`.
docker run --rm \
  -v "$PWD:/workspace" \
  -v /home/rael/solidcraft/.git:/home/rael/solidcraft/.git:ro \
  -v solidcraft-cargo-registry:/usr/local/cargo/registry \
  -v solidcraft-cargo-git:/usr/local/cargo/git \
  -v solidcraft-target-amd64:/workspace/target \
  -w /workspace \
  solidcraft-remote-cross:arm64 \
  bash -c '
    set -euo pipefail
    {
      cargo build --message-format=json --profile ci --target x86_64-unknown-linux-gnu -p solidcraft
      cargo test --no-run --message-format=json --profile ci --target x86_64-unknown-linux-gnu \
        -p solidcraft -p solidcraft-ui-egui --lib --test scenarios
    } | python3 -c "
import json, shlex, sys
mapping = {
    (\"solidcraft\", \"bin\", False): \"SOLIDCRAFT_BIN\",
    (\"solidcraft\", \"lib\", True): \"APP_TEST_BIN\",
    (\"solidcraft_ui_egui\", \"lib\", True): \"UI_TEST_BIN\",
    (\"scenarios\", \"test\", True): \"SCEN_TEST_BIN\",
}
found = {}
for line in sys.stdin:
    line = line.strip()
    if not line.startswith(\"{\"):
        continue
    msg = json.loads(line)
    if msg.get(\"reason\") == \"compiler-artifact\" and msg.get(\"executable\"):
        t = msg[\"target\"]
        is_test = bool(msg.get(\"profile\", {}).get(\"test\", False))
        for kind in t[\"kind\"]:
            var = mapping.get((t[\"name\"], kind, is_test))
            if var:
                found[var] = msg[\"executable\"]
missing = [v for v in mapping.values() if v not in found]
if missing:
    raise SystemExit(f\"missing expected executables: {missing}\")
with open(\"/workspace/target/x86_64-t03-bins.env\", \"w\") as f:
    for var in [\"SOLIDCRAFT_BIN\", \"APP_TEST_BIN\", \"UI_TEST_BIN\", \"SCEN_TEST_BIN\"]:
        out = f\"{var}={shlex.quote(found[var])}\"
        f.write(out + \"\n\")
        print(out)
"
  '

docker run --rm --platform linux/amd64 \
  -v "$PWD:/workspace:ro" \
  -v solidcraft-target-amd64:/workspace/target:ro \
  -w /workspace \
  solidcraft-remote-runtime:amd64 \
  bash -c '
    set -euo pipefail
    uname -a
    source /workspace/target/x86_64-t03-bins.env
    file "$SOLIDCRAFT_BIN" "$APP_TEST_BIN" "$UI_TEST_BIN" "$SCEN_TEST_BIN"
    SOLIDCRAFT_SERVE_SMOKE_BIN="$SOLIDCRAFT_BIN" "$APP_TEST_BIN" \
      serve::tests startup::tests system_quit::tests single_instance::tests
    "$UI_TEST_BIN" \
      hosted::tests \
      desktop_box_dialog_apply_edit_cancel_and_history_preserve_analytic_results \
      desktop_repeated_off_thread_apply_and_feature_edit_do_not_accumulate_worker_handles \
      apply_off_thread_tests::cancel_while_computing_applies_nothing \
      apply_off_thread_tests::ok_computes_off_the_window_thread_saying_so_then_applies \
      apply_off_thread_tests::ok_computing_off_the_window_thread_does_not_apply_in_the_frame_it_starts \
      apply_off_thread_tests::changed_document_rejects_a_completed_result
    SOLIDCRAFT_FORMS_PROTOTYPE=1 "$UI_TEST_BIN" \
      hosted::tests::hosted_constructor_avoids_render_worker_and_ambient_forms_env
    "$SCEN_TEST_BIN" s38_view_anim_no_jump s01_box_fillet_hole_shell
  '
```
