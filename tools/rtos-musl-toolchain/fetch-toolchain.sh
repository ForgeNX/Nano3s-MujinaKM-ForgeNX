#!/bin/bash
# Fetches the prebuilt RISC-V musl cross toolchain used to rebuild
# rtos_core.elf (RT-Smart big core on the K230).
#
# Source: Kendryte download server, K230 toolchain directory
#   https://download.kendryte.com/k230/toolchain/
# Archive: riscv64-unknown-linux-musl-rv64imafdcv-lp64d-20221120.tar.bz2
#   sha256 ed3202a2a23ad9275ba5bf9915bc678c721e0049f86d916e7af3a88ea41d6b19
# Compiler: riscv64-unknown-linux-musl-gcc (GCC) 12.0.1 20220505 (prerelease)
#   same GCC version string as the shipped rtos_core.elf (.comment).
# The archive extracts to riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/,
# the same directory name the rtos_core Makefile and build_wsl.sh expect.
#
# Usage:
#   bash fetch-toolchain.sh [DEST_DIR]      # default: /workspace/toolchains
#   export PATH=<DEST_DIR>/riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/bin:$PATH
#   cd rtos_core && bash tools/install_sdk.sh && make
#
# Needs bzip2. Not byte-identical to the shipped elf: see README.md here.
set -euo pipefail

DEST="${1:-/workspace/toolchains}"
NAME="riscv64-unknown-linux-musl-rv64imafdcv-lp64d-20221120.tar.bz2"
URL="https://download.kendryte.com/k230/toolchain/$NAME"
SHA="ed3202a2a23ad9275ba5bf9915bc678c721e0049f86d916e7af3a88ea41d6b19"

mkdir -p "$DEST"
cd "$DEST"
if [ ! -f "$NAME" ]; then
    curl -fL -o "$NAME" "$URL"
fi
echo "$SHA  $NAME" | sha256sum -c -
if [ ! -x riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/bin/riscv64-unknown-linux-musl-gcc ]; then
    tar xjf "$NAME"
fi
riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/bin/riscv64-unknown-linux-musl-gcc --version | head -1
