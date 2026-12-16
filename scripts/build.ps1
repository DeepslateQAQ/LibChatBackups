#!/usr/bin/env pwsh
# Build LibChatBackups for the host Windows platform into dist/.
#
# Outputs:
#   dist/lcb.exe, dist/rikkelivo.exe              single-file CLI binaries
#   dist/lcb_ffi.dll                              FFI cdylib
#   dist/*.whl                                    abi3 Python wheel
#   dist/sdk/                                     relocatable C++17 CMake SDK
#   dist/native/<rid>/lcb_node.node              Node.js addon (win-x64 or win-arm64)
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$dist = if ($env:LCB_DIST) { $env:LCB_DIST } else { Join-Path $root "dist" }
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
$env:CARGO_TARGET_DIR = $targetDir

function Fail([string]$message) {
    Write-Error $message
    exit 1
}

function Invoke-Checked([string]$exe, [string[]]$arguments) {
    & $exe @arguments
    if ($LASTEXITCODE -ne 0) {
        Fail "$exe $($arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
}

# Locate cargo from a rustup toolchain directory when it is not on PATH.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $candidates = @()
    if ($env:CARGO_HOME) { $candidates += (Join-Path $env:CARGO_HOME "bin") }
    $candidates += (Join-Path $env:USERPROFILE ".cargo\bin")
    $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
    $rustupToolchains = Join-Path $rustupHome "toolchains"
    if (Test-Path $rustupToolchains) {
        $allDirs = Get-ChildItem $rustupToolchains -Directory
        $preferred = @($allDirs | Where-Object { $_.Name -like "*1.97*" })
        $others = @($allDirs | Where-Object { $_.Name -notlike "*1.97*" } | Sort-Object Name -Descending)
        foreach ($dir in @($preferred) + @($others)) { $candidates += (Join-Path $dir.FullName "bin") }
    }
    foreach ($candidate in $candidates) {
        if (Test-Path (Join-Path $candidate "cargo.exe")) {
            $env:Path = "$candidate;$env:Path"
            break
        }
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Fail "cargo not found; install Rust 1.97+ or add a rustup toolchain to PATH"
}

# Host platform naming (LibChatBackups RID; also used by the Node addon loader).
$archName = $env:PROCESSOR_ARCHITECTURE
if ($archName -eq "ARM64") {
    $rid = "win-arm64"
} else {
    $rid = "win-x64"
}
$ffiName = "lcb_ffi.dll"

New-Item -ItemType Directory -Force -Path $dist | Out-Null
$releaseDir = Join-Path $targetDir "release"

# 1. CLI: both entry points, built from the same lcb-cli crate.
Write-Host "==> Building CLI binaries (lcb, rikkelivo)"
Invoke-Checked "cargo" @("build", "--locked", "--release", "-p", "lcb-cli", "--bins")
Copy-Item -Force (Join-Path $releaseDir "lcb.exe") (Join-Path $dist "lcb.exe")
Copy-Item -Force (Join-Path $releaseDir "rikkelivo.exe") (Join-Path $dist "rikkelivo.exe")

# 2. FFI cdylib shared by the C/C++ and C# bindings.
Write-Host "==> Building FFI library ($ffiName)"
Invoke-Checked "cargo" @("build", "--locked", "--release", "-p", "lcb-ffi")
Copy-Item -Force (Join-Path $releaseDir $ffiName) (Join-Path $dist $ffiName)
$importLib = Join-Path $releaseDir "lcb_ffi.dll.lib"
if (Test-Path $importLib) {
    Copy-Item -Force $importLib (Join-Path $dist "lcb_ffi.dll.lib")
    $plainImportLib = Join-Path $releaseDir "lcb_ffi.lib"
    if (Test-Path $plainImportLib) {
        Copy-Item -Force $plainImportLib (Join-Path $dist "lcb_ffi.lib")
    }
}

# 3. Python abi3 wheel (maturin).
Write-Host "==> Building abi3 Python wheel"
if (Get-Command maturin -ErrorAction SilentlyContinue) {
    Invoke-Checked "maturin" @("build", "--release", "--locked", "--out", $dist)
} elseif (Get-Command python -ErrorAction SilentlyContinue) {
    Invoke-Checked "python" @("-m", "maturin", "build", "--release", "--locked", "--out", $dist)
} else {
    Fail "maturin not found; install it with 'pip install maturin'"
}

# 4. Relocatable C++ CMake SDK.
$cppProject = Join-Path $root "bindings\cpp"
$cppCMake = Join-Path $cppProject "CMakeLists.txt"
if (-not (Test-Path $cppCMake)) {
    Fail "bindings/cpp/CMakeLists.txt is missing"
}
if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
    Fail "cmake not found"
}
Write-Host "==> Building and installing CMake SDK into dist/sdk"
$sdkDir = Join-Path $dist "sdk"
if (Test-Path $sdkDir) {
    Remove-Item -Recurse -Force $sdkDir
}
$sdkBuildDir = Join-Path $root "build\cpp"
Invoke-Checked "cmake" @(
    "-S", $cppProject,
    "-B", $sdkBuildDir,
    "-DLCB_BUILD_TESTS=OFF",
    "-DLCB_LIBRARY_DIR=$releaseDir",
    "-DCMAKE_INSTALL_PREFIX=$sdkDir"
)
Invoke-Checked "cmake" @("--build", $sdkBuildDir, "--config", "Release")
Invoke-Checked "cmake" @("--install", $sdkBuildDir, "--config", "Release")
# Keep the installed SDK self-contained so it stays usable after relocation.
$sdkLibDir = Join-Path $sdkDir "lib"
$sdkBinDir = Join-Path $sdkDir "bin"
if (-not (Test-Path (Join-Path $sdkLibDir $ffiName)) -and -not (Test-Path (Join-Path $sdkBinDir $ffiName))) {
    New-Item -ItemType Directory -Force -Path $sdkLibDir | Out-Null
    Copy-Item -Force (Join-Path $dist $ffiName) (Join-Path $sdkLibDir $ffiName)
}
$distImportLib = Join-Path $dist "lcb_ffi.dll.lib"
if ((Test-Path $distImportLib) -and -not (Test-Path (Join-Path $sdkLibDir "lcb_ffi.dll.lib"))) {
    New-Item -ItemType Directory -Force -Path $sdkLibDir | Out-Null
    Copy-Item -Force $distImportLib (Join-Path $sdkLibDir "lcb_ffi.dll.lib")
}
$distPlainImportLib = Join-Path $dist "lcb_ffi.lib"
if ((Test-Path $distPlainImportLib) -and -not (Test-Path (Join-Path $sdkLibDir "lcb_ffi.lib"))) {
    New-Item -ItemType Directory -Force -Path $sdkLibDir | Out-Null
    Copy-Item -Force $distPlainImportLib (Join-Path $sdkLibDir "lcb_ffi.lib")
}

# 5. Node.js native addon.
$nodeProject = Join-Path $root "bindings\node"
if (-not (Test-Path (Join-Path $nodeProject "package.json"))) {
    Fail "bindings/node/package.json is missing"
}
if (-not (Get-Command npm -ErrorAction SilentlyContinue)) {
    Fail "npm not found (Node.js 22+ required)"
}
Write-Host "==> Building Node.js addon ($rid)"
Push-Location $root
try {
    Invoke-Checked "npm" @("--prefix", $nodeProject, "run", "build")
} finally {
    Pop-Location
}
$nodeAddon = Join-Path $nodeProject "native\$rid\lcb_node.node"
if (-not (Test-Path $nodeAddon)) {
    Fail "Node addon was not produced at $nodeAddon"
}
$distNodeDir = Join-Path $dist "native\$rid"
New-Item -ItemType Directory -Force -Path $distNodeDir | Out-Null
Copy-Item -Force $nodeAddon (Join-Path $distNodeDir "lcb_node.node")

Write-Host "Built LibChatBackups for $rid in $dist"
Write-Host "  CLI:    $(Join-Path $dist 'lcb.exe'), $(Join-Path $dist 'rikkelivo.exe')"
Write-Host "  FFI:    $(Join-Path $dist $ffiName)"
Write-Host "  SDK:    $sdkDir"
Write-Host "  Node:   $(Join-Path $distNodeDir 'lcb_node.node')"
