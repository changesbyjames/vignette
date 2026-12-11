# The image Linux distributions of vignette-native build in (`node scripts/native-dist.mjs --docker`):
# Ubuntu 22.04, so the binaries run on glibc 2.35 and later. The base is pinned by its index digest
# (amd64 and arm64); Rust is the repository's toolchain; Node runs the distribution script.
FROM ubuntu:22.04@sha256:b000e69a50ff940390233025e7a337fb8469b509e2334fa4d018ac30f3e18cdb

ARG RUST_TOOLCHAIN
ARG NODE_VERSION=24.23.0
ARG NODE_SHA256_X64=2fc22187ff0f84142061112bb34fa8e1f5161172f0735b8aa98ba45917fa2369
ARG NODE_SHA256_ARM64=2887a787e600588c0bac69748f8544b5627aff1e6957634225e6f59940297d7b

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/node/bin:$PATH

# Building: compilers, CMake and Ninja (CEF's wrapper library), libclang (FFmpeg's bindings).
# Running (the build checks the executables start): the libraries libcef.so links.
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils file git build-essential pkg-config cmake ninja-build clang libclang-dev \
      libnss3 libnspr4 libatk1.0-0 libatk-bridge2.0-0 libcups2 libdrm2 libxkbcommon0 libxcomposite1 \
      libxdamage1 libxfixes3 libxrandr2 libxext6 libx11-6 libxcb1 libgbm1 libpango-1.0-0 libcairo2 \
      libasound2 libdbus-1-3 libexpat1 libglib2.0-0 \
    && rm -rf /var/lib/apt/lists/*

RUN case "$(uname -m)" in \
      x86_64) arch=x64; sha="$NODE_SHA256_X64" ;; \
      aarch64) arch=arm64; sha="$NODE_SHA256_ARM64" ;; \
      *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;; \
    esac \
    && curl -fsSLo /tmp/node.tar.xz "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-${arch}.tar.xz" \
    && echo "$sha  /tmp/node.tar.xz" | sha256sum -c - \
    && mkdir -p /usr/local/node && tar -xJf /tmp/node.tar.xz -C /usr/local/node --strip-components=1 \
    && rm /tmp/node.tar.xz

RUN test -n "$RUST_TOOLCHAIN" \
    && curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$RUST_TOOLCHAIN" \
    && chmod -R a+rwX "$RUSTUP_HOME" "$CARGO_HOME"
