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

# Cross-compile x86_64 test binaries on ARM64 and execute them in linux/amd64
docker run --rm \
  -v "$PWD:/workspace" \
  -v /home/rael/solidcraft/.git:/home/rael/solidcraft/.git:ro \
  -v solidcraft-cargo-registry:/usr/local/cargo/registry \
  -v solidcraft-cargo-git:/usr/local/cargo/git \
  -v solidcraft-target-amd64:/workspace/target \
  -w /workspace \
  solidcraft-remote-cross:arm64 \
  cargo test --no-run --profile ci --target x86_64-unknown-linux-gnu \
    -p solidcraft-ui-egui --lib --test scenarios

docker run --rm --platform linux/amd64 \
  -v "$PWD:/workspace" \
  -v solidcraft-target-amd64:/workspace/target:ro \
  -w /workspace \
  solidcraft-remote-runtime:amd64 \
  bash -c 'uname -m && target/x86_64-unknown-linux-gnu/ci/deps/solidcraft_ui_egui-* hosted::tests'
```
