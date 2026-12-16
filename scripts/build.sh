#!/usr/bin/env bash
# Build LibChatBackups for the host platform into dist/.
#
# Outputs:
#   dist/lcb, dist/rikkelivo                     single-file CLI binaries (both entry points)
#   dist/liblcb_ffi.so|liblcb_ffi.dylib          FFI cdylib
#   dist/*.whl                                   abi3 Python wheel
#   dist/sdk/                                    relocatable C++17 CMake SDK
#   dist/native/<platform>-<arch>/lcb_node.node  Node.js addon
#
# Requirements on PATH (or in a rustup toolchain directory for cargo):
#   Rust 1.97+, Python 3.10+, maturin, CMake, a C++17 compiler, Node.js 22+, npm.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

DIST="${LCB_DIST:-$ROOT/dist}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
export CARGO_TARGET_DIR="$TARGET_DIR"

fail() {
    echo "error: $*" >&2
    exit 1
}

# Locate cargo from a rustup toolchain directory when it is not on PATH.
if ! command -v cargo >/dev/null 2>&1; then
    RUSTUP_BASE="${RUSTUP_HOME:-$HOME/.rustup}"
    for dir in \
        "$RUSTUP_BASE"/toolchains/*1.97*/bin \
        "$RUSTUP_BASE"/toolchains/*/bin \
        "${CARGO_HOME:-$HOME/.cargo}/bin" \
        "$HOME"/.cargo/bin; do
        if [ -x "$dir/cargo" ]; then
            PATH="$dir:$PATH"
            export PATH
            break
        fi
    done
fi
command -v cargo >/dev/null 2>&1 || fail "cargo not found; install Rust 1.97+ or add a rustup toolchain to PATH"
command -v rustc >/dev/null 2>&1 || fail "rustc not found alongside cargo"

# Resolve the host platform naming (LibChatBackups RID).
UNAME_S="$(uname -s)"
UNAME_M="$(uname -m)"
case "$UNAME_S" in
    Linux)
        OS_ID="linux"
        FFI_NAME="liblcb_ffi.so"
        BIN_SUFFIX=""
        ;;
    Darwin)
        OS_ID="osx"
        FFI_NAME="liblcb_ffi.dylib"
        BIN_SUFFIX=""
        ;;
    MINGW* | MSYS* | CYGWIN*)
        OS_ID="win"
        FFI_NAME="lcb_ffi.dll"
        BIN_SUFFIX=".exe"
        ;;
    *)
        fail "unsupported operating system: $UNAME_S (use scripts/build.ps1 on Windows)"
        ;;
esac
case "$UNAME_M" in
    x86_64 | amd64)
        ARCH_ID="x64"
        ;;
    aarch64 | arm64)
        ARCH_ID="arm64"
        ;;
    *)
        fail "unsupported architecture: $UNAME_M"
        ;;
esac
RID="${OS_ID}-${ARCH_ID}"

mkdir -p "$DIST"

# 1. CLI: both entry points, built from the same lcb-cli crate.
echo "==> Building CLI binaries (lcb, rikkelivo)"
cargo build --locked --release -p lcb-cli --bins
cp "$TARGET_DIR/release/lcb${BIN_SUFFIX}" "$DIST/lcb${BIN_SUFFIX}"
cp "$TARGET_DIR/release/rikkelivo${BIN_SUFFIX}" "$DIST/rikkelivo${BIN_SUFFIX}"
chmod +x "$DIST/lcb${BIN_SUFFIX}" "$DIST/rikkelivo${BIN_SUFFIX}"

# 2. FFI cdylib shared by the C/C++ and C# bindings.
echo "==> Building FFI library ($FFI_NAME)"
cargo build --locked --release -p lcb-ffi
cp "$TARGET_DIR/release/$FFI_NAME" "$DIST/$FFI_NAME"
if [ -f "$TARGET_DIR/release/lcb_ffi.dll.lib" ]; then
    cp "$TARGET_DIR/release/lcb_ffi.dll.lib" "$DIST/lcb_ffi.dll.lib"
fi

# 3. Python abi3 wheel (maturin).
if command -v maturin >/dev/null 2>&1; then
    MATURIN=(maturin)
elif python3 -c 'import maturin' >/dev/null 2>&1; then
    MATURIN=(python3 -m maturin)
else
    fail "maturin not found; install it with 'pip install maturin'"
fi
echo "==> Building abi3 Python wheel"
"${MATURIN[@]}" build --release --locked --out "$DIST"

# 4. Relocatable C++ CMake SDK.
if [ ! -f "$ROOT/bindings/cpp/CMakeLists.txt" ]; then
    fail "bindings/cpp/CMakeLists.txt is missing"
fi
command -v cmake >/dev/null 2>&1 || fail "cmake not found"
echo "==> Building and installing CMake SDK into dist/sdk"
SDK_BUILD_DIR="$ROOT/build/cpp"
rm -rf "$DIST/sdk"
cmake -S "$ROOT/bindings/cpp" -B "$SDK_BUILD_DIR" \
    -DLCB_BUILD_TESTS=OFF \
    -DLCB_LIBRARY_DIR="$TARGET_DIR/release" \
    -DCMAKE_INSTALL_PREFIX="$DIST/sdk"
cmake --build "$SDK_BUILD_DIR" --config Release
cmake --install "$SDK_BUILD_DIR" --config Release
# Keep the installed SDK self-contained so it stays usable after relocation.
if [ -d "$DIST/sdk" ] && [ ! -e "$DIST/sdk/lib/$FFI_NAME" ] && [ ! -e "$DIST/sdk/bin/$FFI_NAME" ]; then
    mkdir -p "$DIST/sdk/lib"
    cp "$DIST/$FFI_NAME" "$DIST/sdk/lib/$FFI_NAME"
fi
if [ -f "$DIST/lcb_ffi.dll.lib" ] && [ -d "$DIST/sdk/lib" ] && [ ! -e "$DIST/sdk/lib/lcb_ffi.dll.lib" ]; then
    cp "$DIST/lcb_ffi.dll.lib" "$DIST/sdk/lib/lcb_ffi.dll.lib"
fi

# 5. Node.js native addon.
if [ ! -f "$ROOT/bindings/node/package.json" ]; then
    fail "bindings/node/package.json is missing"
fi
command -v node >/dev/null 2>&1 || fail "node not found (Node.js 22+ required)"
command -v npm >/dev/null 2>&1 || fail "npm not found (Node.js 22+ required)"
echo "==> Building Node.js addon ($RID)"
npm --prefix "$ROOT/bindings/node" run build
NODE_ADDON="$ROOT/bindings/node/native/$RID/lcb_node.node"
[ -f "$NODE_ADDON" ] || fail "Node addon was not produced at $NODE_ADDON"
mkdir -p "$DIST/native/$RID"
cp "$NODE_ADDON" "$DIST/native/$RID/lcb_node.node"

echo "Built LibChatBackups for $RID in $DIST"
echo "  CLI:    $DIST/lcb${BIN_SUFFIX}, $DIST/rikkelivo${BIN_SUFFIX}"
echo "  FFI:    $DIST/$FFI_NAME"
echo "  Wheel:  $(ls "$DIST"/*.whl 2>/dev/null | sed -n '1p')"
echo "  SDK:    $DIST/sdk"
echo "  Node:   $DIST/native/$RID/lcb_node.node"
