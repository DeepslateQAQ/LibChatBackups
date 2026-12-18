"""Test the Node.js command line, including the interactive wizard under a PTY."""

from __future__ import annotations

import json
import os
import re
import select
import subprocess
import sys
import zipfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from backup_fixtures import make_backup, read_observables

try:  # PTY interaction is POSIX-only.
    import pty
except ImportError:  # pragma: no cover - Windows
    pty = None


_LATEST_ROOM = 35


@dataclass
class _Result:
    returncode: int
    stdout: str
    stderr: str


def _run(binary: list[str], args, *, cwd: Path | None = None,
         timeout: int = 120) -> _Result:
    """Run non-interactively; stdin is never a terminal and cannot hang."""
    completed = subprocess.run(
        [*binary, *(str(arg) for arg in args)],
        cwd=cwd,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
        env={**os.environ, "TERM": "dumb", "LC_ALL": "zh_CN.UTF-8"},
    )
    return _Result(completed.returncode, completed.stdout, completed.stderr)


def _run_pty(binary: list[str], args, answers: str, *, cwd: Path,
             timeout: int = 60) -> _Result:
    """Run the wizard with stdin/stdout on a PTY and feed prepared answers."""
    assert pty is not None
    master, slave = pty.openpty()
    try:
        process = subprocess.Popen(
            [*binary, *(str(arg) for arg in args)],
            cwd=cwd,
            stdin=slave,
            stdout=slave,
            stderr=subprocess.PIPE,
            env={**os.environ, "TERM": "xterm", "LC_ALL": "zh_CN.UTF-8"},
        )
    finally:
        os.close(slave)
    try:
        os.write(master, answers.encode("utf-8"))
    except OSError:  # The child may have exited before reading anything.
        pass
    try:
        stderr = process.communicate(timeout=timeout)[1]
    except subprocess.TimeoutExpired:
        process.kill()
        process.communicate()
        raise AssertionError("interactive CLI did not finish")
    chunks: list[bytes] = []
    while True:
        try:
            chunk = os.read(master, 65536)
        except OSError:
            break
        if not chunk:
            break
        chunks.append(chunk)
    os.close(master)
    return _Result(
        process.returncode,
        b"".join(chunks).decode("utf-8", "replace"),
        stderr.decode("utf-8", "replace"),
    )


# ---------------------------------------------------------------------------
# Help and version never touch the source
# ---------------------------------------------------------------------------

def test_root_help_shows_source_first_usage(lcb):
    result = _run(lcb, ["--help"])
    assert result.returncode == 0
    assert re.search(r"SOURCE\s+\[OPTIONS\]", result.stdout)
    assert "SOURCE --to <FORMAT>" in result.stdout
    assert "--to" in result.stdout
    assert "to-rikkahub" not in result.stdout
    assert "to-kelivo" not in result.stdout


def test_version_does_not_require_source(lcb, tmp_path):
    result = _run(lcb, ["--version"], cwd=tmp_path)
    assert result.returncode == 0
    assert re.search(r"version \d+\.\d+\.\d+", result.stdout)
    assert result.stderr == ""


def test_help_does_not_validate_missing_source(lcb, tmp_path):
    result = _run(lcb, ["missing.zip", "--help"], cwd=tmp_path)
    assert result.returncode == 0
    assert "SOURCE" in result.stdout
    assert "不存在" not in result.stderr


def test_empty_invocation_is_usage_error(lcb):
    result = _run(lcb, [])
    assert result.returncode == 2
    assert "SOURCE" in result.stderr


def test_missing_source_argument_is_usage_error(lcb):
    result = _run(lcb, ["--to", "kelivo"])
    assert result.returncode == 2
    assert "SOURCE" in result.stderr


def test_missing_target_non_tty_is_usage_error(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    result = _run(lcb, [source])
    assert result.returncode == 2
    assert "--to" in result.stderr


def test_missing_output_value_cannot_swallow_strict(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _run(lcb, [source, "--to", "kelivo", "-o", "--strict"], cwd=tmp_path)
    assert result.returncode == 2
    assert not (tmp_path / "--strict").exists()


# ---------------------------------------------------------------------------
# Pure parameter mode
# ---------------------------------------------------------------------------

def test_parameter_mode_converts_without_prompts(lcb, tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    original = source.read_bytes()
    output = tmp_path / "out.zip"
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 0
    assert output.exists()
    assert "转换完成" in result.stdout
    assert "覆盖范围" in result.stderr
    assert "新建输出" in result.stderr
    assert source.read_bytes() == original
    view = read_observables(output)
    assert (view["conversations"], view["messages"]) == (2, 6)
    assert view["selected_text"] == "answer-v2"


def test_lossy_success_is_exit_zero_and_stderr(lcb, tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    output = tmp_path / "out.zip"
    result = _run(lcb, [source, "--to", "kelivo", "-o", output])
    assert result.returncode == 0
    assert "转换完成" in result.stdout
    assert "损失[" in result.stderr
    assert "损失[工作区]" in result.stderr
    assert "[workspace_metadata_only]" in result.stderr
    assert "Only workspace metadata" not in result.stderr


def test_default_output_latest_and_legacy_names(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="cuplivo", kind="json",
                         version=2)
    work = tmp_path / "work"
    work.mkdir()
    result = _run(lcb, [source, "--to", "kelivo"], cwd=work)
    assert result.returncode == 0
    latest = tmp_path / "src.kelivo.zip"
    assert latest.exists()
    assert not (work / "src.kelivo.zip").exists()
    assert read_observables(latest)["kind"] == "kelivo-archive"
    result = _run(lcb, [source, "--to", "kelivo", "--legacy"], cwd=work)
    assert result.returncode == 0
    legacy = tmp_path / "src.kelivo.legacy.zip"
    assert legacy.exists()
    assert not (work / "src.kelivo.legacy.zip").exists()
    view = read_observables(legacy)
    assert (view["kind"], view["format_version"]) == ("kelivo-json", 1)


def test_output_is_relative_to_caller_cwd(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    work = tmp_path / "work"
    work.mkdir()
    result = _run(lcb, [source, "--to", "rikkahub", "-o", "relative.zip"],
                  cwd=work)
    assert result.returncode == 0
    assert (work / "relative.zip").exists()
    assert not (tmp_path / "relative.zip").exists()


@pytest.mark.skipif(os.name != "posix", reason="POSIX pipe semantics")
@pytest.mark.parametrize("command", ["formats", "view", "bad-flag"])
def test_closed_cli_pipe_preserves_exit_status(lcb, tmp_path, command):
    args = [command]
    if command == "view":
        args.append(make_backup(tmp_path / "backup.zip", app="kelivo", kind="json", version=1))
    usage_error = command == "bad-flag"
    if usage_error:
        args = ["--bad-flag"]
    # Close the reader before spawning: small outputs can otherwise fit in the
    # pipe before a real consumer has a chance to exit.
    reader, writer = os.pipe()
    os.close(reader)
    with os.fdopen(writer, "wb") as pipe:
        result = subprocess.run(
            [*lcb, *args], stdin=subprocess.DEVNULL, timeout=15,
            stdout=subprocess.PIPE if usage_error else pipe,
            stderr=pipe if usage_error else subprocess.PIPE,
        )
    assert result.returncode == (2 if usage_error else 0)
    assert (result.stdout if usage_error else result.stderr) == b""


def test_failure_prints_no_success_summary(lcb, tmp_path):
    source = tmp_path / "broken.zip"
    source.write_bytes(b"not a zip")
    result = _run(lcb, [source, "--to", "kelivo"])
    assert result.returncode == 1
    assert "转换完成" not in result.stdout
    assert "错误" in result.stderr and "format.unknown" in result.stderr


def test_readable_unicode_and_markup_paths(lcb, tmp_path):
    source = make_backup(tmp_path / "[备份] 中文.zip", app="kelivo",
                         kind="json", version=1)
    output = tmp_path / "[输出] 中文.zip"
    result = _run(lcb, [source, "--to", "rikkahub", "-o", output])
    assert result.returncode == 0
    assert output.exists()
    assert read_observables(output)["kind"] == "rh-sqlite"


@pytest.mark.skipif(sys.platform != "linux", reason="raw Linux argv bytes")
@pytest.mark.parametrize("name", ["lcb", "rikkelivo"])
def test_non_utf8_source_path_preserves_raw_bytes(name, tmp_path, request):
    cli = request.getfixturevalue(name)
    source = make_backup(tmp_path / os.fsdecode(b"src-\xff.zip"), app="kelivo",
                         kind="json", version=1)
    original = source.read_bytes()
    # A lossy argv decoder must not redirect the read to this different file.
    (tmp_path / "src-\ufffd.zip").write_bytes(b"not a backup")
    args = [source.name, "--to", "kelivo", "-o"]
    rejected = _run(cli, [*args, source.name, "--force"], cwd=tmp_path)
    assert rejected.returncode == 1 and "output.protected" in rejected.stderr
    result = _run(cli, [*args, "converted.zip"], cwd=tmp_path)
    assert result.returncode == 0, result.stderr
    assert read_observables(tmp_path / "converted.zip")["conversations"] == 2
    assert source.read_bytes() == original


def test_read_only_target_is_usage_error(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    result = _run(lcb, [source, "--to", "chatgpt", "-o", tmp_path / "out.zip"])
    assert result.returncode == 2
    assert "不可写" in result.stderr
    assert not (tmp_path / "out.zip").exists()


def test_legacy_rejected_for_cherry_studio(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    result = _run(lcb, [source, "--to", "cherry-studio", "--legacy",
                        "-o", tmp_path / "out.zip"])
    assert result.returncode == 2
    assert "cherry-studio" in result.stderr
    assert "legacy" in result.stderr
    assert not (tmp_path / "out.zip").exists()


def test_strict_lossy_conversion_refuses_output(lcb, tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    output = tmp_path / "strict.zip"
    result = _run(lcb, [source, "--to", "kelivo", "--strict", "-o", output])
    assert result.returncode == 1
    assert "convert.lossy" in result.stderr
    assert "严格模式" in result.stderr and "损失[工作区]" in result.stderr
    assert "转换完成" not in result.stdout
    assert not output.exists()


def test_merge_into_requires_matching_target_format(lcb, tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    base = make_backup(tmp_path / "base.zip", app="kelivo", kind="json",
                       version=1)
    output = tmp_path / "merged.zip"
    result = _run(lcb, [source, "--to", "rikkahub", "--merge-into", base,
                        "-o", output])
    assert result.returncode == 2
    assert "--merge-into" in result.stderr
    assert "rikkahub" in result.stderr
    assert not output.exists()


def test_merge_into_keeps_base_and_imported_conversations(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    base = make_backup(tmp_path / "base.zip", app="rikkahub", kind="rh",
                       version=31)
    output = tmp_path / "merged.zip"
    result = _run(lcb, [source, "--to", "rikkahub", "--merge-into", base,
                        "-o", output])
    assert result.returncode == 0
    assert "转换完成" in result.stdout
    view = read_observables(output)
    assert (view["conversations"], view["messages"]) == (4, 12)


def test_credential_exclusion_is_reported_without_secrets(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="native",
                         version=3)
    result = _run(lcb, [source, "--to", "kelivo", "--exclude-credentials"])
    assert result.returncode == 0
    assert "credentials_excluded" in result.stderr
    assert "fixture-key" not in result.stdout + result.stderr


@pytest.mark.parametrize("flag", ["--password-file", "--base-password-file",
                                  "--output-password-file"])
def test_force_cannot_replace_a_password_file(lcb, tmp_path, flag):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    password = tmp_path / "key.txt"
    password.write_bytes(b"synthetic-secret\n")
    output = password
    args = [source, "--to", "kelivo", flag, password]
    if flag == "--base-password-file":
        base = tmp_path / "base.zip"
        base.write_bytes(source.read_bytes())
        args.extend(["--merge-into", base])
    if flag == "--password-file":
        output = tmp_path / "alias.txt"
        os.link(password, output)
    result = _run(lcb, [*args, "-o", output, "--force"])
    assert result.returncode == 1
    assert "output.protected" in result.stderr
    assert "synthetic-secret" not in result.stdout + result.stderr
    assert output.samefile(password)
    assert password.read_bytes() == b"synthetic-secret\n"


def test_encrypted_output_uses_kbackup_suffix(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    password = tmp_path / "password.txt"
    password.write_bytes(b"secret\n")
    result = _run(lcb, [source, "--to", "kelivo",
                        "--output-password-file", password], cwd=tmp_path)
    assert result.returncode == 0
    output = tmp_path / "src.kelivo.kbackup"
    assert output.exists()
    assert not (tmp_path / "src.kelivo.zip").exists()
    assert "aes256gcm" in result.stderr
    assert "secret" not in result.stderr


def test_password_file_strips_one_trailing_newline(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    newline_password = tmp_path / "newline.txt"
    newline_password.write_bytes(b"secret\n")
    plain_password = tmp_path / "plain.txt"
    plain_password.write_bytes(b"secret")
    double_newline = tmp_path / "double.txt"
    double_newline.write_bytes(b"secret\n\n")

    encrypted = tmp_path / "encrypted.kbackup"
    result = _run(lcb, [source, "--to", "kelivo", "-o", encrypted,
                        "--output-password-file", newline_password])
    assert result.returncode == 0
    assert "secret" not in result.stderr

    decrypted = tmp_path / "decrypted.zip"
    result = _run(lcb, [encrypted, "--to", "kelivo",
                        "--password-file", plain_password,
                        "--allow-plaintext", "-o", decrypted])
    assert result.returncode == 0
    assert "secret" not in result.stderr
    assert read_observables(decrypted)["conversations"] == 2

    rejected = tmp_path / "rejected.zip"
    result = _run(lcb, [encrypted, "--to", "kelivo",
                        "--password-file", double_newline,
                        "--allow-plaintext", "-o", rejected])
    assert result.returncode == 1
    assert "password.invalid_or_corrupt" in result.stderr
    assert not rejected.exists()


# ---------------------------------------------------------------------------
# Deprecated syntax
# ---------------------------------------------------------------------------

def test_deprecated_commands_are_hidden(lcb):
    result = _run(lcb, ["--help"])
    assert result.returncode == 0
    assert "to-rikkahub" not in result.stdout
    assert "to-kelivo" not in result.stdout


def test_deprecated_to_rikkahub_defaults_to_latest(rikkelivo, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    output = tmp_path / "old.zip"
    result = _run(rikkelivo, ["to-rikkahub", source, output])
    assert result.returncode == 0
    assert output.exists()
    assert result.stderr.count("已弃用") == 1
    assert "lcb SOURCE --to rikkahub" in result.stderr
    assert read_observables(output)["schema_version"] == _LATEST_ROOM


def test_deprecated_to_kelivo_legacy_is_json1(rikkelivo, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="rikkahub", kind="rh",
                         version=_LATEST_ROOM)
    output = tmp_path / "old.zip"
    result = _run(rikkelivo, ["to-kelivo", source, output, "--legacy"])
    assert result.returncode == 0
    assert result.stderr.count("已弃用") == 1
    assert "lcb SOURCE --to kelivo" in result.stderr
    view = read_observables(output)
    assert (view["kind"], view["format_version"]) == ("kelivo-json", 1)


def test_source_named_like_command_via_double_dash(lcb, tmp_path):
    make_backup(tmp_path / "to-kelivo", app="kelivo", kind="json", version=1)
    result = _run(lcb, ["--", "to-kelivo", "--to", "rikkahub",
                        "-o", "out.zip"], cwd=tmp_path)
    assert result.returncode == 0
    assert (tmp_path / "out.zip").exists()


def test_output_named_like_command_is_not_dispatched(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    result = _run(lcb, [source, "--output", "to-kelivo", "--to", "rikkahub"],
                  cwd=tmp_path)
    assert result.returncode == 0
    assert (tmp_path / "to-kelivo").exists()


# ---------------------------------------------------------------------------
# Wizard under a real PTY: prompt order, default-No and cancellation
# ---------------------------------------------------------------------------

@pytest.mark.skipif(pty is None, reason="interactive picker needs a POSIX PTY")
@pytest.mark.parametrize("keys", ["\x1b[B", "\t", "cupl"])
def test_wizard_navigates_and_filters_writable_targets(lcb, tmp_path, keys):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json", version=1)
    output = tmp_path / "picked.zip"
    result = _run_pty(lcb, ["convert", source, "-o", output], keys + "\ny\n", cwd=tmp_path)
    assert result.returncode == 0, (result.stdout, result.stderr)
    with zipfile.ZipFile(output) as archive:
        assert json.loads(archive.read("manifest.json"))["formatVersion"] == 4


@pytest.mark.skipif(pty is None, reason="interactive wizard needs a POSIX PTY")
def test_wizard_prompt_order_defaults_to_no_and_cancels(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    result = _run_pty(lcb, [source], "\n\n", cwd=tmp_path)
    assert result.returncode == 130
    prompts = ["检测结果", "目标应用:", "转换预览", "[y/N]"]
    positions = [result.stdout.index(prompt) for prompt in prompts]
    assert positions == sorted(positions)
    assert "已取消" in result.stderr
    assert not (tmp_path / "src.kelivo.zip").exists()


@pytest.mark.skipif(pty is None, reason="interactive wizard needs a POSIX PTY")
def test_wizard_declines_overwrite_before_publishing(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    output = tmp_path / "src.kelivo.zip"
    output.write_bytes(b"keep me")
    result = _run_pty(lcb, [source], "\nn\n", cwd=tmp_path)
    assert result.returncode == 130
    assert "已存在，覆盖？" in result.stdout
    assert "开始转换并发布？" not in result.stdout
    assert output.read_bytes() == b"keep me"


@pytest.mark.skipif(pty is None, reason="interactive wizard needs a POSIX PTY")
def test_wizard_confirmations_publish_replacing_existing(lcb, tmp_path):
    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json",
                         version=1)
    output = tmp_path / "src.kelivo.zip"
    output.write_bytes(b"old")
    result = _run_pty(lcb, [source], "\ny\ny\n", cwd=tmp_path)
    assert result.returncode == 0
    first = result.stdout.index("[y/N]", result.stdout.index("已存在，覆盖？"))
    assert first < result.stdout.rindex("[y/N]") < result.stdout.index("转换完成")
    assert "转换完成" in result.stdout
    assert "仅替换" in result.stderr
    assert read_observables(output)["conversations"] == 2


@pytest.mark.skipif(pty is None, reason="interactive wizard needs a POSIX PTY")
def test_wizard_hides_output_password_and_restores_echo_on_mismatch(lcb, tmp_path):
    import termios

    source = make_backup(tmp_path / "src.zip", app="kelivo", kind="json", version=1)
    output = tmp_path / "encrypted.kbackup"
    master, slave = pty.openpty()
    try:
        process = subprocess.Popen(
            [*lcb, source, "--to", "kelivo", "--encryption", "aes256gcm", "-o", output],
            stdin=slave, stdout=slave, stderr=subprocess.PIPE,
            env={**os.environ, "TERM": "xterm", "LC_ALL": "zh_CN.UTF-8"},
        )
        try:
            screen = b""
            for prompt, secret in [("输出口令", b"first-secret"),
                                   ("再次输入输出口令", b"second-secret")]:
                while prompt.encode() not in screen:
                    assert select.select([master], [], [], 10)[0], screen
                    screen += os.read(master, 4096)
                assert not termios.tcgetattr(slave)[3] & termios.ECHO
                os.write(master, secret + b"\n")
            stderr = process.communicate(timeout=10)[1]
            assert termios.tcgetattr(slave)[3] & termios.ECHO
            while select.select([master], [], [], 0)[0]:
                screen += os.read(master, 4096)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
    finally:
        os.close(master)
        os.close(slave)
    assert process.returncode == 2
    assert b"secret" not in screen + stderr
    assert not output.exists()
