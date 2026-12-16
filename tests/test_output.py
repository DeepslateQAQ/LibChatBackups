"""Publication protection observable from the CLI: source aliases, force,
existing destinations and cleanup.  Writer fault injection and publish races
live in the Rust storage tests, not here.
"""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import pytest

from backup_fixtures import make_backup, read_observables

_REPO_ROOT = Path(__file__).resolve().parents[1]


def _binary() -> Path:
    """Resolve ``lcb`` without ever falling back to a PATH binary."""
    override = os.environ.get("LCB_BINARY")
    if override:
        candidate = Path(override)
        if candidate.is_file():
            return candidate
        pytest.skip(f"LCB_BINARY is set to {candidate}, but it is missing")
    suffix = ".exe" if os.name == "nt" else ""
    for profile in ("release", "debug"):
        candidate = _REPO_ROOT / "target" / profile / f"lcb{suffix}"
        if candidate.is_file():
            return candidate
    pytest.skip(
        "lcb was not found under target/release or target/debug; "
        "build it with `cargo build -p lcb-cli --bins` or set LCB_BINARY")


@pytest.fixture(scope="session")
def lcb() -> Path:
    return _binary()


def _run(lcb: Path, args, *, cwd: Path | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        [str(lcb), *(str(arg) for arg in args)],
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=120,
        env={**os.environ, "TERM": "dumb"},
    )


def _source(tmp_path: Path) -> Path:
    return make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                       version=1)


# ---------------------------------------------------------------------------
# Source aliases
# ---------------------------------------------------------------------------

def test_output_cannot_replace_source_with_force(lcb, tmp_path):
    source = _source(tmp_path)
    original = source.read_bytes()
    result = _run(lcb, [source, "--to", "kelivo", "-o", source, "--force"])
    assert result.returncode == 1
    assert "output.protected" in result.stderr
    assert source.read_bytes() == original


def test_output_symlink_to_source_is_rejected(lcb, tmp_path):
    source = _source(tmp_path)
    link = tmp_path / "link.zip"
    try:
        link.symlink_to(source)
    except OSError as error:  # Windows without symlink privileges.
        pytest.skip(f"symlinks unavailable: {error}")
    original = source.read_bytes()
    result = _run(lcb, [source, "--to", "kelivo", "-o", link, "--force"])
    assert result.returncode == 1
    assert "output.protected" in result.stderr
    assert link.is_symlink()
    assert source.read_bytes() == original


def test_output_hardlink_to_source_is_rejected(lcb, tmp_path):
    source = _source(tmp_path)
    link = tmp_path / "hard.zip"
    os.link(source, link)
    assert link.stat().st_ino == source.stat().st_ino
    original = source.read_bytes()
    result = _run(lcb, [source, "--to", "kelivo", "-o", link, "--force"])
    assert result.returncode == 1
    assert "output.protected" in result.stderr
    assert link.stat().st_ino == source.stat().st_ino
    assert source.read_bytes() == original


# ---------------------------------------------------------------------------
# Existing outputs and force
# ---------------------------------------------------------------------------

def test_existing_output_without_force_is_usage_error(lcb, tmp_path):
    source = _source(tmp_path)
    output = tmp_path / "out.zip"
    output.write_bytes(b"existing")
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 2
    assert "已存在" in result.stderr
    assert output.read_bytes() == b"existing"


def test_force_replaces_existing_output(lcb, tmp_path):
    source = _source(tmp_path)
    original = source.read_bytes()
    output = tmp_path / "out.zip"
    output.write_bytes(b"existing")
    result = _run(lcb, [source, "--to", "kelivo", "-o", output, "--force"])
    assert result.returncode == 0
    assert output.read_bytes() != b"existing"
    assert "仅替换" in result.stderr
    assert source.read_bytes() == original
    assert read_observables(output)["conversations"] == 2


# ---------------------------------------------------------------------------
# Destination shape and cleanup
# ---------------------------------------------------------------------------

def test_missing_parent_directory_is_rejected(lcb, tmp_path):
    source = _source(tmp_path)
    output = tmp_path / "missing" / "out.zip"
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 2
    assert "输出目录不存在" in result.stderr
    assert not output.exists()


def test_directory_output_is_rejected(lcb, tmp_path):
    source = _source(tmp_path)
    output = tmp_path / "folder"
    output.mkdir()
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 2
    assert "目录" in result.stderr
    assert output.is_dir()


def test_successful_publish_leaves_no_temporary_files(lcb, tmp_path):
    source = _source(tmp_path)
    output = tmp_path / "out.zip"
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 0
    assert output.exists()
    assert not list(tmp_path.glob(".lcb-*.tmp"))
