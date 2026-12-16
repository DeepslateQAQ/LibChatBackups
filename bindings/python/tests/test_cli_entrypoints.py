import os
import subprocess
import sys
import sysconfig
from pathlib import Path

import libchatbackups
import pytest


@pytest.mark.parametrize("name", ["lcb", "rikkelivo"])
def test_installed_commands_preserve_filename_and_exit_status(name, tmp_path, chatgpt_parts):
    suffix = ".exe" if os.name == "nt" else ""
    script = Path(sysconfig.get_path("scripts")) / (name + suffix)
    source = chatgpt_parts.parent / "historical" / "kelivo-json1.zip"
    filename = os.fsdecode(b"src-\xff.zip") if sys.platform.startswith("linux") else "备份.zip"
    original = source.read_bytes()
    local = tmp_path / filename
    local.write_bytes(original)

    def run(*args):
        return subprocess.run(
            [script, *args], cwd=tmp_path, stdin=subprocess.DEVNULL,
            capture_output=True, env={**os.environ, "TERM": "dumb"}, timeout=15,
        )

    rejected = run(filename, "--to", "kelivo", "-o", filename, "--force")
    assert rejected.returncode == 1
    assert b"output.protected" in rejected.stderr
    assert local.read_bytes() == original
    success = run(filename, "--to", "kelivo", "-o", "result.zip")
    assert success.returncode == 0, success.stderr
    with libchatbackups.parse(tmp_path / "result.zip") as converted:
        assert converted.list("conversation")


def test_python_cli_returns_usage_error_without_source(capfd):
    assert libchatbackups.run_cli(["lcb", "--to", "kelivo"]) == 2
    assert "SOURCE" in capfd.readouterr().err
