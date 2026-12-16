#!/usr/bin/env bash
# Run the Linux build inside a container for either architecture.
#
# Usage:
#   scripts/build-in-container.sh [--arch amd64|arm64] [--cleanup]
#   scripts/build-in-container.sh amd64|arm64
#
# Environment:
#   LCB_CONTAINER_IMAGE  container image (default: ubuntu:24.04)
#
# Outputs are written to dist/ in the repository (CLI binaries, FFI library,
# abi3 wheel, CMake SDK, Node.js addon and Web assets).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

usage() {
    awk 'NR > 1 { if ($0 !~ /^#/) exit; sub(/^# ?/, ""); print }' "$0"
}

ARCH=""
CLEANUP=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch)
            [ "$#" -ge 2 ] || { echo "error: --arch requires a value" >&2; exit 2; }
            ARCH="$2"
            shift 2
            ;;
        --arch=*)
            ARCH="${1#*=}"
            shift
            ;;
        --cleanup)
            CLEANUP=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        amd64 | x86_64 | arm64 | aarch64)
            ARCH="$1"
            shift
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [ -z "$ARCH" ]; then
    ARCH="$(uname -m)"
fi

case "$ARCH" in
    x86_64 | amd64 | x64 | linux/amd64)
        DOCKER_PLATFORM="linux/amd64"
        ARCH_TAG="amd64"
        RID="linux-x64"
        ;;
    aarch64 | arm64 | linux/arm64)
        DOCKER_PLATFORM="linux/arm64"
        ARCH_TAG="arm64"
        RID="linux-arm64"
        ;;
    *)
        echo "error: unsupported architecture '$ARCH' (use amd64 or arm64)" >&2
        exit 2
        ;;
esac

command -v docker >/dev/null 2>&1 || { echo "error: docker not found" >&2; exit 1; }

IMAGE="${LCB_CONTAINER_IMAGE:-ubuntu:24.04}"
BUILD_ROOT="/work/build/container-$ARCH_TAG"
RUSTUP_VOLUME="lcb-$ARCH_TAG-rustup"
CARGO_VOLUME="lcb-$ARCH_TAG-cargo"

if [ "$CLEANUP" = "1" ]; then
    docker volume rm "$RUSTUP_VOLUME" "$CARGO_VOLUME" >/dev/null 2>&1 || true
    rm -rf "$ROOT/build/container-$ARCH_TAG"
fi

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    docker pull --platform "$DOCKER_PLATFORM" "$IMAGE"
fi

# The inner script installs the build prerequisites, pins Rust 1.97 and
# wasm-bindgen-cli 0.2.130, then calls scripts/build.sh for the host container
# architecture. Cargo caches live in named volumes; the target directory is
# architecture-specific so x64 and arm64 builds do not clobber each other.
docker run --rm \
    --platform "$DOCKER_PLATFORM" \
    -v "$ROOT:/work" \
    -w /work \
    -v "$RUSTUP_VOLUME:/root/.rustup" \
    -v "$CARGO_VOLUME:/root/.cargo" \
    -e CARGO_TARGET_DIR="$BUILD_ROOT/target" \
    -e LCB_CONTAINER_ARCH_TAG="$ARCH_TAG" \
    -e LCB_DIST="/work/dist" \
    "$IMAGE" bash -lc '
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
export PATH="/root/.cargo/bin:/root/.local/bin:$PATH"

apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    ca-certificates curl git gnupg build-essential cmake pkg-config \
    python3 python3-venv python3-dev xz-utils

# Node.js 22 and npm.
if ! command -v node >/dev/null 2>&1 || [ "$(node --version | sed "s/^v//" | cut -d. -f1)" -lt 22 ]; then
    curl -fsSL https://deb.nodesource.com/setup_22.x | bash -
    apt-get install -y -qq nodejs
fi

# Rust 1.97 with the wasm target and pinned wasm-bindgen-cli.
if ! command -v cargo >/dev/null 2>&1; then
    curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.97.0
fi
rustup target add wasm32-unknown-unknown >/dev/null
if ! command -v wasm-bindgen >/dev/null 2>&1 || [ "$(wasm-bindgen --version 2>/dev/null | awk "{print \$2}")" != "0.2.130" ]; then
    cargo install wasm-bindgen-cli --version 0.2.130 --force
fi

# Python packaging tool (maturin) in a cached virtual environment.
PYTHON_VENV="/work/build/container-${LCB_CONTAINER_ARCH_TAG}/venv"
if [ ! -x "$PYTHON_VENV/bin/maturin" ]; then
    python3 -m venv "$PYTHON_VENV"
    "$PYTHON_VENV/bin/python" -m pip install --quiet --upgrade pip maturin
fi
export PATH="$PYTHON_VENV/bin:$PATH"
export VIRTUAL_ENV="$PYTHON_VENV"

git config --global --add safe.directory /work

if [ -f bindings/node/package.json ]; then
    if [ -f bindings/node/package-lock.json ]; then
        npm --prefix bindings/node ci --no-audit --no-fund
    else
        npm --prefix bindings/node install --no-audit --no-fund
    fi
fi

bash scripts/build.sh

if [ -f bindings/node/package.json ] && node -e "const p=require(\"./bindings/node/package.json\");process.exit(p.scripts&&p.scripts[\"build:web\"]?0:1)"; then
    npm --prefix bindings/node run build:web
fi
'

echo "Built LibChatBackups $RID inside $IMAGE ($DOCKER_PLATFORM)"
echo "Artifacts are in $ROOT/dist"
