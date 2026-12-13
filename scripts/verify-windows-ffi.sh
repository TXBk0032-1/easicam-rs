#!/usr/bin/env bash
# 在 Linux x86_64 上检查 Win7 目标，验证 Windows 接口共用的无平台依赖代码。
set -euo pipefail
cd "$(dirname "$0")/.."

export KANI_HOME="$PWD/target/ffi-verification"
version=0.68.0
archive="kani-$version-x86_64-unknown-linux-gnu.tar.gz"
sha=32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3
mkdir -p "$KANI_HOME"
if ! echo "$sha  $KANI_HOME/$archive" | sha256sum --check --status 2>/dev/null; then
    curl --fail --location --retry 3 --proto '=https' \
        "https://github.com/model-checking/kani/releases/download/kani-$version/$archive" \
        --output "$KANI_HOME/$archive"
fi
echo "$sha  $KANI_HOME/$archive" | sha256sum --check
tar -xzf "$KANI_HOME/$archive" -C "$KANI_HOME"

# Win7、Miri 和 Kani 使用同一个固定 nightly，不改项目的稳定版工具链。
install="$KANI_HOME/kani-$version"
RUSTUP_TOOLCHAIN=$(cat "$install/rust-toolchain-version")
export RUSTUP_TOOLCHAIN
rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component miri,rust-src --no-self-update

# Win7 启用独立的视频后端。连同测试一起检查条件编译，无需链接 Windows SDK。
cargo check --locked --all-targets --target x86_64-win7-windows-msvc -Zbuild-std \
    --target-dir "$KANI_HOME/win7"

sysroot=$(rustc --print sysroot)
ln -sfn "$sysroot" "$install/toolchain"
export PATH="$install/bin:$PATH"
export LD_LIBRARY_PATH="$sysroot/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export MIRI_SYSROOT="$KANI_HOME/miri-$RUSTUP_TOOLCHAIN"
cargo miri setup

suite=verification/windows_ffi.rs
for model in '' '-Zmiri-tree-borrows'; do
    "$sysroot/bin/miri" --sysroot "$MIRI_SYSROOT" --edition=2024 --test \
        -Zmiri-strict-provenance $model "$suite"
done
# 独立编译时告知 rustc 这些生产模块还包含普通测试，保持测试与证明分开运行。
RUSTFLAGS="--check-cfg=cfg(test)" kani-driver "$suite" --output-format terse
