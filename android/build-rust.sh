#!/bin/bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
case "$2" in arm64-v8a) TARGET=aarch64-linux-android;; x86_64) TARGET=x86_64-linux-android;; *) exit 2;; esac
TOOLCHAIN="$1/toolchains/llvm/prebuilt/darwin-x86_64/bin"
if [ ! -d "$TOOLCHAIN" ]; then TOOLCHAIN="$1/toolchains/llvm/prebuilt/linux-x86_64/bin"; fi
export CC="$TOOLCHAIN/${TARGET}27-clang"
export AR="$TOOLCHAIN/llvm-ar"
export "CARGO_TARGET_$(printf '%s' "$TARGET" | tr '[:lower:]-' '[:upper:]_')_LINKER=$CC"
cargo build --lib --locked --release --target "$TARGET" --manifest-path "$ROOT/native/core/Cargo.toml"
cp "$ROOT/native/core/target/$TARGET/release/libpocket_core.a" "$3"
