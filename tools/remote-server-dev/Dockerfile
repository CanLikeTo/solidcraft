# syntax=docker/dockerfile:1
# Reproducible development and verification container for the remote-server
# proof (M0/T02 and follow-up milestones). Supports both native linux/arm64
# development and linux/amd64 verification from the same pinned toolchain.

ARG RUST_VERSION=1.99.1
ARG TRUNK_VERSION=0.21.14
ARG WASM_BINDGEN_VERSION=0.2.129

FROM rust:${RUST_VERSION}-slim-bookworm

ARG TRUNK_VERSION
ARG WASM_BINDGEN_VERSION

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates \
      chromium \
      curl \
      fonts-dejavu-core \
      git \
      libasound2-dev \
      libegl1 \
      libfontconfig1-dev \
      libgl1-mesa-dev \
      libgl1-mesa-dri \
      libssl-dev \
      libvulkan1 \
      libwayland-dev \
      libx11-dev \
      libxi-dev \
      libxkbcommon-dev \
      libxrandr-dev \
      mesa-vulkan-drivers \
      pkg-config \
      python3 \
      xz-utils \
 && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy \
 && rustup target add wasm32-unknown-unknown

RUN arch="$(uname -m)" \
 && curl -fsSL --retry 5 --retry-all-errors --retry-delay 3 \
      "https://github.com/trunk-rs/trunk/releases/download/v${TRUNK_VERSION}/trunk-${arch}-unknown-linux-gnu.tar.gz" \
    | tar -xz -C /usr/local/bin trunk \
 && chmod +x /usr/local/bin/trunk

RUN arch="$(uname -m)" \
 && tmp="$(mktemp -d)" \
 && if curl -fsSL --retry 3 --retry-delay 2 \
      "https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${WASM_BINDGEN_VERSION}/wasm-bindgen-${WASM_BINDGEN_VERSION}-${arch}-unknown-linux-musl.tar.gz" \
      -o "${tmp}/wasm-bindgen.tar.gz"; then \
      tar -xz -C "${tmp}" -f "${tmp}/wasm-bindgen.tar.gz" \
      && install -m 0755 "${tmp}/wasm-bindgen-${WASM_BINDGEN_VERSION}-${arch}-unknown-linux-musl/wasm-bindgen" /usr/local/bin/wasm-bindgen \
      && install -m 0755 "${tmp}/wasm-bindgen-${WASM_BINDGEN_VERSION}-${arch}-unknown-linux-musl/wasm-bindgen-test-runner" /usr/local/bin/wasm-bindgen-test-runner; \
    else \
      cargo install --locked --root /usr/local wasm-bindgen-cli --version "${WASM_BINDGEN_VERSION}"; \
    fi \
 && rm -rf "${tmp}"

ENV CHROME=/usr/bin/chromium

RUN rustc --version \
 && cargo --version \
 && rustfmt --version \
 && cargo clippy --version \
 && trunk --version \
 && wasm-bindgen --version \
 && chromium --version

WORKDIR /workspace
