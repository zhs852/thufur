FROM debian:trixie-slim AS signing
RUN apt-get update && apt-get install -y --no-install-recommends osslsigncode && rm -rf /var/lib/apt/lists/*

FROM rust:1.99.1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
    clang libclang-dev lld llvm osslsigncode openssl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy rustfmt \
    && rustup target add aarch64-pc-windows-msvc \
    && cargo install --locked bindgen-cli --version 0.73.2
RUN rustup component add llvm-tools-preview \
    && rustup target add arm64ec-pc-windows-msvc i686-pc-windows-msvc x86_64-pc-windows-msvc \
    && task_rust_bin="$(rustc --print target-libdir)/../bin" \
    && ln -s "$task_rust_bin/rust-lld" /usr/local/bin/lld-link \
    && ln -s "$task_rust_bin/llvm-readobj" /usr/local/bin/llvm-readobj \
    && ln -s "$task_rust_bin/llvm-nm" /usr/local/bin/llvm-nm
