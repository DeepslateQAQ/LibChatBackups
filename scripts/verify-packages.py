#!/usr/bin/env python3
"""Verify LibChatBackups distributable artifacts in isolated consumers.

Uses only the Python standard library. Every check runs in a temporary
directory. Missing host artifacts are reported as SKIP (never PASS); a failed
check prints the reason and makes the script exit with status 1.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

FFI_NAMES = {
    "linux": "liblcb_ffi.so",
    "osx": "liblcb_ffi.dylib",
    "win": "lcb_ffi.dll",
}


class SkipCheck(Exception):
    """The artifact needed for this check is not present in dist."""


class CheckFailed(Exception):
    """The check ran and failed."""


def host_platform_family() -> str:
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "darwin":
        return "osx"
    if sys.platform in ("win32", "cygwin", "msys"):
        return "win"
    raise CheckFailed(f"unsupported verification platform: {sys.platform}")


def host_arch() -> str:
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        return "x64"
    if machine in ("aarch64", "arm64"):
        return "arm64"
    return machine


def host_rid() -> str:
    return f"{host_platform_family()}-{host_arch()}"


def host_ffi_name() -> str:
    return FFI_NAMES[host_platform_family()]


def executable_name(base: str) -> str:
    return base + ".exe" if sys.platform == "win32" else base


def tail(text: str, limit: int = 1400) -> str:
    text = (text or "").strip()
    if len(text) <= limit:
        return text
    return "..." + text[-limit:]


def read_workspace_version(repo: Path) -> str:
    text = (repo / "Cargo.toml").read_text(encoding="utf-8")
    try:
        section = text.split("[workspace.package]", 1)[1].split("\n[", 1)[0]
    except IndexError:
        section = text
    match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', section)
    if not match:
        raise CheckFailed("could not determine workspace version from Cargo.toml")
    return match.group(1)


def rel_rank(path: Path, dist: Path, host: str) -> tuple:
    relative = path.relative_to(dist)
    text = relative.as_posix()
    return (0 if host in text else 1, len(relative.parts), text)


def path_rid(path: Path) -> str | None:
    matches = re.findall(r"(?:linux|osx|win)-(?:x64|arm64)", path.as_posix())
    return matches[-1] if matches else None


def host_scoped_ok(path: Path, ctx: "Context") -> bool:
    try:
        relative = path.relative_to(ctx.dist)
    except ValueError:
        relative = path
    rid = path_rid(relative)
    return rid is None or rid == ctx.host_rid


def find_cargo() -> str | None:
    found = shutil.which("cargo")
    if found:
        return found
    home = Path.home()
    names = ("cargo", "cargo.exe")
    rustup_home = Path(os.environ.get("RUSTUP_HOME", str(home / ".rustup")))
    toolchains = rustup_home / "toolchains"
    if toolchains.is_dir():
        dirs = sorted(
            (entry for entry in toolchains.iterdir() if entry.is_dir()),
            key=lambda entry: (0 if "1.97" in entry.name else 1, entry.name),
        )
        for directory in dirs:
            for name in names:
                candidate = directory / "bin" / name
                if candidate.is_file():
                    return str(candidate)
    cargo_home = Path(os.environ.get("CARGO_HOME", str(home / ".cargo")))
    for base in (home / ".cargo" / "bin", cargo_home / "bin"):
        for name in names:
            candidate = base / name
            if candidate.is_file():
                return str(candidate)
    return None


class Context:
    def __init__(self, dist: Path, repo: Path, tmp: Path):
        self.dist = dist
        self.repo = repo
        self.tmp = tmp
        self.fixture = repo / "tests" / "fixtures" / "chatgpt-parts"
        self.platform = host_platform_family()
        self.arch = host_arch()
        self.host_rid = host_rid()
        self.version = read_workspace_version(repo)
        self.cargo = find_cargo()
        self._rust_default = None
        self._rust_minimal = None

    def env_with_cargo(self) -> dict:
        env = os.environ.copy()
        if self.cargo:
            bin_dir = str(Path(self.cargo).parent)
            env["PATH"] = bin_dir + os.pathsep + env.get("PATH", "")
        env.setdefault("CARGO_TERM_COLOR", "never")
        return env


def run_cmd(cmd, *, cwd=None, env=None, timeout=600):
    try:
        return subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
    except FileNotFoundError as error:
        raise CheckFailed(f"command not found: {cmd[0]}") from error
    except PermissionError as error:
        raise CheckFailed(f"cannot execute {cmd[0]}: {error}") from error
    except subprocess.TimeoutExpired as error:
        raise CheckFailed(f"command timed out after {timeout}s: {cmd[0]}") from error


def require_success(proc, what: str):
    if proc.returncode != 0:
        output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"{what} failed (exit {proc.returncode}): {output}")
    return proc


def verify_zip_output(output: Path, what: str) -> tuple[int, int]:
    if not output.is_file():
        raise CheckFailed(f"{what} reported success but wrote no output file")
    size = output.stat().st_size
    if size == 0:
        raise CheckFailed(f"{what} output file is empty")
    with output.open("rb") as handle:
        magic = handle.read(4)
    if not magic.startswith(b"PK"):
        raise CheckFailed(f"{what} output is not a ZIP archive (magic {magic!r})")
    try:
        with zipfile.ZipFile(output) as archive:
            names = archive.namelist()
            if not names:
                raise CheckFailed(f"{what} output ZIP archive has no entries")
            bad = archive.testzip()
    except zipfile.BadZipFile as error:
        raise CheckFailed(f"{what} output is not a valid ZIP archive: {error}") from error
    if bad is not None:
        raise CheckFailed(f"{what} output ZIP entry failed CRC check: {bad}")
    return size, len(names)


def find_wheel(ctx: Context):
    wheels = sorted(
        ctx.dist.rglob("*.whl"), key=lambda p: rel_rank(p, ctx.dist, ctx.host_rid)
    )
    if not wheels:
        return None
    compatible = [path for path in wheels if wheel_is_compatible(path, ctx)]
    if not compatible:
        raise SkipCheck(f"no wheel compatible with {ctx.host_rid} in dist")
    return compatible[0]


def wheel_is_compatible(path: Path, ctx: Context) -> bool:
    name = path.name.lower()
    if "none-any" in name:
        return True
    if ctx.platform == "linux":
        if "macosx" in name or "win" in name:
            return False
        if "linux" not in name:
            return False
        if ctx.arch == "x64":
            return "x86_64" in name or "amd64" in name
        if ctx.arch == "arm64":
            return "aarch64" in name or "arm64" in name
    elif ctx.platform == "osx":
        if "macosx" not in name:
            return False
        if ctx.arch == "x64":
            return "x86_64" in name or "universal2" in name or "universal" in name
        if ctx.arch == "arm64":
            return "arm64" in name or "universal2" in name
    elif ctx.platform == "win":
        if ctx.arch == "x64":
            return "win_amd64" in name
        if ctx.arch == "arm64":
            return "win_arm64" in name
    return False


def find_tarball(ctx: Context):
    tarballs = [
        path
        for pattern in ("*.tgz", "*.tar.gz")
        for path in ctx.dist.rglob(pattern)
        if path.is_file()
    ]
    if not tarballs:
        return None
    tarballs.sort(key=lambda p: rel_rank(p, ctx.dist, ctx.host_rid))
    return tarballs[0]


def find_nupkg(ctx: Context):
    packages = sorted(
        ctx.dist.rglob("*.nupkg"), key=lambda p: rel_rank(p, ctx.dist, ctx.host_rid)
    )
    return packages[0] if packages else None


def sdk_prefix_from_config(config: Path) -> Path:
    parts = config.parts
    cmake_index = None
    for index, part in enumerate(parts):
        if part == "cmake":
            cmake_index = index
            break
    if cmake_index is not None:
        for index in range(cmake_index - 1, -1, -1):
            if parts[index] in ("lib", "lib64", "share"):
                return Path(*parts[:index])
    return config.parents[2] if len(config.parents) >= 3 else config.parent


def find_sdk_prefix(ctx: Context):
    configs = [
        config
        for config in ctx.dist.rglob("LibChatBackupsConfig.cmake")
        if host_scoped_ok(sdk_prefix_from_config(config), ctx)
    ]
    if not configs:
        return None

    def rank(config: Path) -> tuple:
        prefix = sdk_prefix_from_config(config)
        relative = config.relative_to(ctx.dist)
        return (
            0 if ctx.host_rid in prefix.as_posix() else 1,
            len(relative.parts),
            relative.as_posix(),
        )

    configs.sort(key=rank)
    return sdk_prefix_from_config(configs[0])


RUST_DEFAULT_MAIN = r'''
use lcb_codecs::{Capabilities, Codec, Detection, Document, Error, Input, ParseOptions};

struct Duplicate(&'static str);

impl Codec for Duplicate {
    fn id(&self) -> &'static str {
        self.0
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read: true,
            ..Default::default()
        }
    }
    fn detect(&self, _: &Input) -> Result<Detection, Error> {
        Ok(Detection::miss(self.id()))
    }
    fn parse(&self, _: &Input, _: &ParseOptions) -> Result<Document, Error> {
        Err(Error::new("format.unknown", "unrecognized"))
    }
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "formats".to_string());
    if mode == "formats" {
        let ids: Vec<String> = lcb_codecs::formats()
            .into_iter()
            .map(|format| format.id)
            .collect();
        let expected = [
            "rikkahub",
            "kelivo",
            "cuplivo",
            "cherry-studio",
            "chatgpt",
            "deepseek",
            "xai",
            "claude",
        ];
        assert_eq!(ids, expected, "unexpected default formats: {ids:?}");
        println!("{}", ids.join(","));
    } else if mode == "duplicate" {
        let mut registry = lcb_codecs::registry();
        let before = registry.formats().len();
        match registry.register(Box::new(Duplicate("chatgpt"))) {
            Err(error) if error.code == "format.duplicate" => {
                assert_eq!(
                    registry.formats().len(),
                    before,
                    "duplicate registration changed the registry"
                );
                println!("{}", error.code);
            }
            Err(error) => panic!("unexpected error code: {}", error.code),
            Ok(()) => panic!("duplicate registration unexpectedly succeeded"),
        }
    } else {
        panic!("unknown mode");
    }
}
'''

RUST_MINIMAL_MAIN = r'''
fn main() {
    let ids: Vec<String> = lcb_codecs::formats()
        .into_iter()
        .map(|format| format.id)
        .collect();
    assert_eq!(ids, ["deepseek"], "unexpected minimal formats: {ids:?}");
    println!("{}", ids.join(","));
}
'''


def write_rust_consumer(ctx: Context, kind: str):
    names = {
        "default": (
            "rust-consumer-default",
            "lcb-consumer-default",
            RUST_DEFAULT_MAIN,
            False,
        ),
        "minimal": (
            "rust-consumer-minimal",
            "lcb-consumer-minimal",
            RUST_MINIMAL_MAIN,
            True,
        ),
    }
    directory_name, package_name, main_rs, minimal = names[kind]
    directory = ctx.tmp / directory_name
    (directory / "src").mkdir(parents=True, exist_ok=True)
    codecs = ctx.repo / "crates" / "lcb-codecs"
    # A Windows runner may put the temporary consumer on a different drive.
    if codecs.drive == directory.drive:
        codecs = Path(os.path.relpath(codecs, directory))
    relative = codecs.as_posix()
    manifest = (
        f'[package]\nname = "{package_name}"\nversion = "0.0.0"\nedition = "2021"\n\n'
        "[workspace]\n\n"
    )
    if minimal:
        manifest += (
            "[features]\ndefault = []\n"
            'deepseek = ["lcb-codecs/deepseek"]\n\n'
        )
        dependency = (
            f'lcb-codecs = {{ path = "{relative}", default-features = false }}\n'
        )
    else:
        dependency = f'lcb-codecs = {{ path = "{relative}" }}\n'
    manifest += "[dependencies]\n" + dependency
    (directory / "Cargo.toml").write_text(manifest, encoding="utf-8")
    (directory / "src" / "main.rs").write_text(main_rs, encoding="utf-8")
    return directory, package_name


def rust_consumer_state(ctx: Context, kind: str):
    attribute = "_rust_default" if kind == "default" else "_rust_minimal"
    state = getattr(ctx, attribute)
    if state is not None:
        return state
    try:
        if not ctx.cargo:
            raise SkipCheck("cargo is not available")
        env = ctx.env_with_cargo()
        target_dir = ctx.tmp / "rust-target"
        env["CARGO_TARGET_DIR"] = str(target_dir)
        directory, package_name = write_rust_consumer(ctx, kind)
        if kind == "default":
            command = [ctx.cargo, "build", "--quiet"]
        else:
            command = [
                ctx.cargo,
                "build",
                "--quiet",
                "--no-default-features",
                "--features",
                "deepseek",
            ]
        proc = run_cmd(command, cwd=directory, env=env, timeout=1200)
        if proc.returncode != 0:
            output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
            raise CheckFailed(f"cargo build failed (exit {proc.returncode}): {output}")
        executable = target_dir / "debug" / executable_name(package_name)
        if not executable.is_file():
            raise CheckFailed(f"Rust consumer binary missing at {executable}")
        state = ("ok", (str(executable), env))
    except SkipCheck as error:
        state = ("skip", str(error))
    except CheckFailed as error:
        state = ("fail", str(error))
    setattr(ctx, attribute, state)
    return state


def check_rust_default_formats(ctx: Context) -> str:
    kind, payload = rust_consumer_state(ctx, "default")
    if kind == "skip":
        raise SkipCheck(payload)
    if kind == "fail":
        raise CheckFailed(payload)
    executable, env = payload
    proc = run_cmd([executable, "formats"], env=env, timeout=120)
    if proc.returncode != 0:
        raise CheckFailed(
            "Rust consumer failed: " + tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        )
    expected = "rikkahub,kelivo,cuplivo,cherry-studio,chatgpt,deepseek,xai,claude"
    actual = proc.stdout.strip()
    if actual != expected:
        raise CheckFailed(f"unexpected formats: {actual!r} (expected {expected!r})")
    return f"8 formats: {actual}"


def check_rust_duplicate(ctx: Context) -> str:
    kind, payload = rust_consumer_state(ctx, "default")
    if kind == "skip":
        raise SkipCheck(payload)
    if kind == "fail":
        raise CheckFailed(payload)
    executable, env = payload
    proc = run_cmd([executable, "duplicate"], env=env, timeout=120)
    if proc.returncode != 0:
        raise CheckFailed(
            "duplicate registration probe failed: "
            + tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        )
    actual = proc.stdout.strip()
    if actual != "format.duplicate":
        raise CheckFailed(f"unexpected duplicate result: {actual!r}")
    return "self-registration returned format.duplicate"


def check_rust_minimal(ctx: Context) -> str:
    kind, payload = rust_consumer_state(ctx, "minimal")
    if kind == "skip":
        raise SkipCheck(payload)
    if kind == "fail":
        raise CheckFailed(payload)
    executable, env = payload
    proc = run_cmd([executable], env=env, timeout=120)
    if proc.returncode != 0:
        raise CheckFailed(
            "minimal feature consumer failed: "
            + tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        )
    actual = proc.stdout.strip()
    if actual != "deepseek":
        raise CheckFailed(f"unexpected minimal formats: {actual!r}")
    return "only deepseek visible"


PYTHON_CHECK = r'''
import sys
import libchatbackups

fixture = sys.argv[1]
ids = [item["id"] for item in libchatbackups.formats()]
if "chatgpt" not in ids:
    raise SystemExit(f"chatgpt missing from formats: {ids}")
document = libchatbackups.parse(fixture)
try:
    document_format = document.format
    diagnostics = document.diagnostics
finally:
    document.close()
if document_format != "chatgpt":
    raise SystemExit(f"unexpected format: {document_format!r}")
if not isinstance(diagnostics, list):
    raise SystemExit(f"diagnostics is not a list: {type(diagnostics)!r}")
print(document_format)
'''


def check_python(ctx: Context) -> str:
    wheel = find_wheel(ctx)
    if wheel is None:
        raise SkipCheck("no Python wheel found in dist")
    with zipfile.ZipFile(wheel) as archive:
        for path in archive.namelist():
            if path.endswith(".dist-info/entry_points.txt"):
                if re.search(rb"(?m)^(?:lcb|rikkelivo)\s*=", archive.read(path)):
                    raise CheckFailed("wheel must not shadow npm commands")
    site = ctx.tmp / "python-site"
    site.mkdir(parents=True, exist_ok=True)
    python = sys.executable
    if subprocess.run(
        [python, "-m", "pip", "--version"], capture_output=True
    ).returncode == 0:
        installer = [python, "-m", "pip", "install", "--disable-pip-version-check"]
    elif uv := shutil.which("uv"):
        installer = [uv, "pip", "install", "--python", python]
    else:
        raise SkipCheck("pip or uv is required to install the Python wheel")
    install = run_cmd(
        [*installer, "--no-deps", "--no-index", "--target", str(site), str(wheel)],
        cwd=ctx.tmp,
        timeout=300,
    )
    require_success(install, "install Python wheel")
    script = ctx.tmp / "python_check.py"
    script.write_text(PYTHON_CHECK, encoding="utf-8")
    env = os.environ.copy()
    env["PYTHONPATH"] = str(site)
    proc = run_cmd(
        [python, "-S", str(script), str(ctx.fixture)], cwd=ctx.tmp, env=env, timeout=300
    )
    if proc.returncode != 0:
        output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"Python consumer failed: {output}")
    actual = proc.stdout.strip()
    if actual != "chatgpt":
        raise CheckFailed(f"unexpected Python parse result: {actual!r}")
    return f"parsed tests/fixtures/chatgpt-parts ({wheel.name})"


NODE_CHECK = r'''
import { parse } from '@deepslateqaq/lcb';

const [fixture, converted] = process.argv.slice(2);

async function verify(input, expected) {
  const document = await parse(input);
  try {
    if (document.format !== expected) {
      throw new Error(`unexpected format: ${document.format}`);
    }
    if (!Array.isArray(document.diagnostics)) {
      throw new Error('diagnostics is not an array');
    }
    if (expected === 'kelivo') {
      const conversations = await document.list('conversation', 0, 10);
      if (conversations.length < 2) {
        throw new Error(`unexpected converted conversation count: ${conversations.length}`);
      }
    }
  } finally {
    await document.close();
  }
}

await verify(fixture, 'chatgpt');
await verify(converted, 'kelivo');
console.log('chatgpt -> kelivo');
'''


def tarball_native_rids(tarball: Path) -> list[str]:
    try:
        with tarfile.open(tarball, "r:*") as archive:
            names = archive.getnames()
    except (tarfile.TarError, OSError) as error:
        raise CheckFailed(f"cannot read npm tarball: {error}") from error
    rids: list[str] = []
    for name in names:
        parts = name.split("/")
        for index, part in enumerate(parts[:-2]):
            if (
                part == "native"
                and index + 2 < len(parts)
                and parts[index + 2] == "lcb_node.node"
            ):
                rid = parts[index + 1]
                if rid not in rids:
                    rids.append(rid)
    return rids


def check_node(ctx: Context) -> str:
    tarball = find_tarball(ctx)
    if tarball is None:
        raise SkipCheck("no npm tarball found in dist")
    rids = tarball_native_rids(tarball)
    expected_rids = {"linux-x64", "linux-arm64", "osx-x64", "osx-arm64", "win-x64"}
    missing_rids = sorted(expected_rids - set(rids))
    if missing_rids:
        raise CheckFailed(
            f"npm tarball is missing native modules: {', '.join(missing_rids)}"
        )
    if ctx.host_rid not in rids:
        raise SkipCheck(f"npm tarball has no native module for {ctx.host_rid}")
    npm = shutil.which("npm")
    node = shutil.which("node")
    if not npm or not node:
        raise SkipCheck("node/npm are not available")
    consumer = ctx.tmp / "node-consumer"
    consumer.mkdir(parents=True, exist_ok=True)
    (consumer / "package.json").write_text(
        json.dumps(
            {"name": "lcb-verify-consumer", "private": True, "type": "module"}
        ),
        encoding="utf-8",
    )
    proc = subprocess.run(
        [
            npm,
            "--offline",
            "install",
            "--no-audit",
            "--no-fund",
            "--ignore-scripts",
            "--loglevel=error",
            str(tarball.resolve()),
        ],
        cwd=consumer,
        capture_output=True,
        text=True,
        timeout=300,
    )
    if proc.returncode != 0:
        output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"npm install failed: {output}")
    # Address the installed shims directly, never an existing global command.
    def run_bin(name, *args):
        shim = consumer / "node_modules" / ".bin" / (name + (".cmd" if os.name == "nt" else ""))
        if not shim.is_file():
            raise CheckFailed(f"npm install did not create {shim}")
        return run_cmd([str(shim), *args], cwd=consumer, timeout=120)

    output = consumer / "kelivo-output.zip"
    convert = run_bin("lcb", str(ctx.fixture), "--to", "kelivo", "-o", output.name)
    require_success(convert, "npm-installed lcb conversion")
    size, entries = verify_zip_output(output, "npm-installed lcb conversion")
    script = consumer / "check.mjs"
    script.write_text(NODE_CHECK, encoding="utf-8")
    proc = run_cmd(
        [node, str(script), str(ctx.fixture), str(output)],
        cwd=consumer,
        timeout=300,
    )
    if proc.returncode != 0:
        output_text = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"Node consumer failed: {output_text}")
    if proc.stdout.strip() != "chatgpt -> kelivo":
        raise CheckFailed(f"unexpected Node parse result: {proc.stdout!r}")
    usage = run_bin("lcb", "--to", "kelivo")
    if usage.returncode != 2:
        detail = tail((usage.stderr or "") + "\n" + (usage.stdout or ""))
        raise CheckFailed(
            f"npm-installed lcb usage error exited {usage.returncode} "
            f"(expected 2): {detail}"
        )
    alias = run_bin("rikkelivo", "--version")
    require_success(alias, "npm-installed rikkelivo --version")
    version_output = alias.stdout.strip()
    if version_output != f"rikkelivo, version {ctx.version}":
        raise CheckFailed(
            f"unexpected rikkelivo --version output: {version_output!r}"
        )
    return (
        f"parsed fixture and converted it with local lcb to kelivo ZIP "
        f"({size} bytes, {entries} entries; native: {', '.join(rids)})"
    )


CPP_CMAKE = r'''
cmake_minimum_required(VERSION 3.16)
project(lcb_verify_consumer LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
find_package(LibChatBackups CONFIG REQUIRED)
add_executable(lcb_verify_consumer main.cpp)
target_link_libraries(lcb_verify_consumer PRIVATE LibChatBackups::lcb)
'''

CPP_MAIN = r'''
#include <libchatbackups.hpp>

#include <filesystem>
#include <iostream>

int main(int argc, char** argv) {
    if (argc < 2) {
        std::cerr << "missing fixture path\n";
        return 2;
    }
    try {
        if (lcb::abi_version() != 1) {
            std::cerr << "unexpected native ABI version\n";
            return 3;
        }
        auto document = lcb::parse(lcb::Input{std::filesystem::path(argv[1])});
        auto format = document.format();
        if (format != "chatgpt") {
            std::cerr << "unexpected format: " << format << "\n";
            return 1;
        }
        std::cout << format << "\n";
        return 0;
    } catch (const lcb::Error& error) {
        std::cerr << error.code << ": " << error.message << "\n";
        return 1;
    }
}
'''


def check_cpp(ctx: Context) -> str:
    sdk = find_sdk_prefix(ctx)
    if sdk is None:
        raise SkipCheck("no CMake SDK (LibChatBackupsConfig.cmake) found in dist")
    cmake = shutil.which("cmake")
    if not cmake:
        raise SkipCheck("cmake is not available")
    relocated = ctx.tmp / "relocated-sdk"
    if relocated.exists():
        shutil.rmtree(relocated)
    shutil.copytree(sdk, relocated)
    consumer = ctx.tmp / "cpp-consumer"
    consumer.mkdir(parents=True, exist_ok=True)
    (consumer / "CMakeLists.txt").write_text(CPP_CMAKE, encoding="utf-8")
    (consumer / "main.cpp").write_text(CPP_MAIN, encoding="utf-8")
    build = ctx.tmp / "cpp-build"
    configure = run_cmd(
        [
            cmake,
            "-S",
            str(consumer),
            "-B",
            str(build),
            f"-DCMAKE_PREFIX_PATH={relocated}",
            "-DCMAKE_BUILD_TYPE=Release",
        ],
        cwd=consumer,
        timeout=300,
    )
    if configure.returncode != 0:
        output = tail((configure.stderr or "") + "\n" + (configure.stdout or ""))
        raise CheckFailed(f"CMake configure failed: {output}")
    compile_proc = run_cmd(
        [cmake, "--build", str(build), "--config", "Release"],
        cwd=consumer,
        timeout=300,
    )
    if compile_proc.returncode != 0:
        output = tail((compile_proc.stderr or "") + "\n" + (compile_proc.stdout or ""))
        raise CheckFailed(f"CMake build failed: {output}")
    expected = executable_name("lcb_verify_consumer")
    executables = [
        path for path in build.rglob(expected) if path.is_file() and path.name == expected
    ]
    if not executables:
        raise CheckFailed("C++ example executable not found after build")
    executable = executables[0]
    env = os.environ.copy()
    lib_dirs = []
    for library in relocated.rglob(host_ffi_name()):
        if library.is_file():
            lib_dirs.append(str(library.parent))
    if not lib_dirs:
        raise CheckFailed(f"relocated SDK is missing {host_ffi_name()}")
    lib_path = os.pathsep.join(dict.fromkeys(lib_dirs))
    path_key = {"linux": "LD_LIBRARY_PATH", "osx": "DYLD_LIBRARY_PATH", "win": "PATH"}[ctx.platform]
    existing = env.get(path_key, "")
    env[path_key] = lib_path + (os.pathsep + existing if existing else "")
    proc = run_cmd(
        [str(executable), str(ctx.fixture.resolve())],
        cwd=consumer,
        env=env,
        timeout=300,
    )
    if proc.returncode != 0:
        output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"C++ example failed: {output}")
    actual = proc.stdout.strip()
    if actual != "chatgpt":
        raise CheckFailed(f"unexpected C++ parse result: {actual!r}")
    return "parsed tests/fixtures/chatgpt-parts via relocated SDK"


CSHARP_PROGRAM = r'''
using System;
using LibChatBackups;

class Program
{
    static int Main(string[] args)
    {
        if (args.Length < 1) return 2;
        try
        {
            var input = Input.FromPath(args[0]);
            using var document = Backups.Parse(input);
            Console.WriteLine(document.Format);
            if (document.Format != "chatgpt") return 1;
            using var plan = Backups.Prepare(
                document, null, new WriteOptions("kelivo") { Strict = false });
            var result = Backups.Write(plan, Output.Bytes());
            if (result.Bytes is null || result.Bytes.Length == 0) return 3;
            Console.WriteLine(result.Bytes.Length);
            return 0;
        }
        catch (Exception error)
        {
            Console.Error.WriteLine(error.ToString());
            return 1;
        }
    }
}
'''

CSHARP_PROJECT = r'''<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net8.0</TargetFramework>
    <ImplicitUsings>enable</ImplicitUsings>
    <Nullable>enable</Nullable>
    <AssemblyName>Consumer</AssemblyName>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="{package_id}" Version="{version}" />
  </ItemGroup>
</Project>
'''


def check_csharp(ctx: Context) -> str:
    nupkg = find_nupkg(ctx)
    if nupkg is None:
        raise SkipCheck("no NuGet package found in dist")
    dotnet = shutil.which("dotnet")
    if not dotnet:
        raise SkipCheck("dotnet SDK is not available")
    with zipfile.ZipFile(nupkg) as archive:
        entries = [entry.replace("\\", "/") for entry in archive.namelist()]
    host_native = [
        entry
        for entry in entries
        if entry.startswith(f"runtimes/{ctx.host_rid}/native/")
        and entry.endswith("/" + host_ffi_name())
    ]
    if not host_native:
        present = sorted(
            {
                entry.split("/")[1]
                for entry in entries
                if entry.startswith("runtimes/") and len(entry.split("/")) > 2
            }
        )
        raise CheckFailed(
            f"NuGet package has no runtimes/{ctx.host_rid}/native/{host_ffi_name()}; "
            f"present RIDs: {present}"
        )
    stem = nupkg.name[: -len(".nupkg")]
    suffix = f".{ctx.version}"
    package_id = stem[: -len(suffix)] if stem.endswith(suffix) else "LibChatBackups"
    feed = ctx.tmp / "nuget-feed"
    feed.mkdir(parents=True, exist_ok=True)
    shutil.copy2(nupkg, feed / nupkg.name)
    consumer = ctx.tmp / "csharp-consumer"
    consumer.mkdir(parents=True, exist_ok=True)
    nuget_config = consumer / "NuGet.config"
    nuget_config.write_text(
        '<?xml version="1.0" encoding="utf-8"?>\n'
        "<configuration>\n"
        "  <packageSources>\n"
        "    <clear />\n"
        "  </packageSources>\n"
        "</configuration>\n",
        encoding="utf-8",
    )
    env = os.environ.copy()
    env.pop("LCB_LIBRARY_DIR", None)
    env["NUGET_PACKAGES"] = str(ctx.tmp / "nuget-cache")
    env["DOTNET_CLI_TELEMETRY_OPTOUT"] = "1"
    env["DOTNET_NOLOGO"] = "1"
    env["DOTNET_SKIP_FIRST_TIME_EXPERIENCE"] = "1"
    proc = run_cmd(
        [
            dotnet,
            "nuget",
            "add",
            "source",
            str(feed.resolve()),
            "--name",
            "local",
            "--configfile",
            str(nuget_config),
        ],
        cwd=consumer,
        env=env,
        timeout=120,
    )
    require_success(proc, "dotnet nuget add source")
    project = consumer / "Consumer.csproj"
    project.write_text(
        CSHARP_PROJECT.replace("{version}", ctx.version).replace(
            "{package_id}", package_id
        ),
        encoding="utf-8",
    )
    (consumer / "Program.cs").write_text(CSHARP_PROGRAM, encoding="utf-8")
    build = run_cmd(
        [dotnet, "build", str(project), "-c", "Release", "-v", "quiet"],
        cwd=consumer,
        env=env,
        timeout=600,
    )
    if build.returncode != 0:
        output = tail((build.stderr or "") + "\n" + (build.stdout or ""))
        raise CheckFailed(f"dotnet build failed: {output}")
    dlls = sorted(
        path
        for path in (consumer / "bin").rglob("Consumer.dll")
        if path.is_file()
    )
    if not dlls:
        raise CheckFailed("C# consumer assembly was not produced")
    proc = run_cmd(
        [dotnet, str(dlls[0]), str(ctx.fixture.resolve())],
        cwd=consumer,
        env=env,
        timeout=300,
    )
    if proc.returncode != 0:
        output = tail((proc.stderr or "") + "\n" + (proc.stdout or ""))
        raise CheckFailed(f"C# consumer failed: {output}")
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    if not lines or lines[0] != "chatgpt":
        raise CheckFailed(f"unexpected C# parse result: {lines!r}")
    if len(lines) < 2 or not lines[1].isdigit() or int(lines[1]) <= 0:
        raise CheckFailed(f"C# consumer did not report kelivo bytes: {lines!r}")
    return (
        f"NuGet package {package_id} {ctx.version} parsed fixture and wrote "
        f"kelivo ({lines[1]} bytes)"
    )


CHECKS = [
    ("rust-default-formats", check_rust_default_formats),
    ("rust-duplicate-id", check_rust_duplicate),
    ("rust-minimal-deepseek", check_rust_minimal),
    ("python-wheel-parse", check_python),
    ("node-package-parse", check_node),
    ("cpp-sdk-parse", check_cpp),
    ("csharp-nuget-parse", check_csharp),
]


def print_table(results: list[tuple[str, str, str]]) -> None:
    name_width = max([len(name) for name, _, _ in results] + [len("CHECK")])
    print(f"{'CHECK':<{name_width}}  {'STATUS':<6}  DETAIL")
    print(f"{'-' * name_width}  {'-' * 6}  {'-' * 6}")
    for name, status, detail in results:
        single_line = " ".join(str(detail).split())
        if len(single_line) > 180:
            single_line = single_line[:177] + "..."
        print(f"{name:<{name_width}}  {status:<6}  {single_line}")


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify LibChatBackups packages in isolated consumers."
    )
    parser.add_argument(
        "--dist",
        default="dist",
        help="directory with built packages (default: dist)",
    )
    parser.add_argument(
        "--repo",
        default=None,
        help="repository root (default: parent of scripts/)",
    )
    parser.add_argument(
        "--require-all", action="store_true", help="fail if any consumer is skipped"
    )
    args = parser.parse_args(argv)
    repo = (
        Path(args.repo).resolve()
        if args.repo
        else Path(__file__).resolve().parent.parent
    )
    if not (repo / "Cargo.toml").is_file():
        print(f"error: repository root not found at {repo}", file=sys.stderr)
        return 1
    dist = Path(args.dist)
    if not dist.is_absolute():
        dist = Path.cwd() / dist
    dist = dist.resolve()
    if not dist.is_dir():
        print(f"error: dist directory not found: {dist}", file=sys.stderr)
        return 1
    # Cargo resolves relative dependencies from the physical consumer directory.
    # On macOS /var is a symlink to /private/var.
    tmp = Path(tempfile.mkdtemp(prefix="lcb-verify-")).resolve()
    results: list[tuple[str, str, str]] = []
    try:
        ctx = Context(dist, repo, tmp)
    except CheckFailed as error:
        shutil.rmtree(tmp, ignore_errors=True)
        print(f"error: {error}", file=sys.stderr)
        return 1
    try:
        for name, check in CHECKS:
            try:
                detail = check(ctx)
                results.append((name, "PASS", detail))
            except SkipCheck as error:
                results.append((name, "SKIP", str(error)))
            except CheckFailed as error:
                results.append((name, "FAIL", str(error)))
            except Exception as error:  # noqa: BLE001 - report per-check failures
                results.append(
                    (name, "FAIL", f"unexpected {type(error).__name__}: {error}")
                )
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print_table(results)
    passed = sum(1 for _, status, _ in results if status == "PASS")
    failed = [name for name, status, _ in results if status == "FAIL"]
    skipped = sum(1 for _, status, _ in results if status == "SKIP")
    print()
    print(
        f"Summary: {passed} passed, {len(failed)} failed, {skipped} skipped"
    )
    if failed:
        print("Failed checks: " + ", ".join(failed))
        return 1
    if args.require_all and skipped:
        print("All package checks are required.")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
