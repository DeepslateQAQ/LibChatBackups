import os
import subprocess
import sys
from pathlib import Path

import libchatbackups
import pytest


def test_edit_prepare_write_returns_bytes(chatgpt_parts) -> None:
    document = libchatbackups.parse(chatgpt_parts)
    conversation = document.list("conversation")[0]

    payload = dict(conversation["data"])
    payload["title"] = "Edited synthetic title"
    document.apply(
        [
            {
                "op": "put",
                "entity": {
                    "kind": "conversation",
                    "id": conversation["id"],
                    "data": payload,
                },
            }
        ]
    )

    plan = libchatbackups.prepare(
        document, libchatbackups.WriteOptions("kelivo", strict=False)
    )
    assert plan.format == "kelivo"
    assert plan.counts.get("conversation", 0) >= 1

    result = libchatbackups.write(plan)
    assert isinstance(result["bytes"], bytes)
    assert result["bytes"][:4] == b"PK\x03\x04"
    assert result["counts"] == plan.counts
    assert result["diagnostics"] == plan.diagnostics


def test_direct_conversion_preserves_path_and_diagnostics(chatgpt_parts, tmp_path):
    source = chatgpt_parts.parent / "historical" / "kelivo-drift3.zip"
    name = os.fsdecode(b"backup-\xff.zip") if sys.platform.startswith("linux") else "backup.zip"
    options = libchatbackups.WriteOptions("kelivo", strict=False, exclude_credentials=True)
    output = tmp_path / name
    result = libchatbackups.convert(source, options, output)
    assert Path(result["path"]).samefile(output)
    assert any(d["code"] == "credentials_excluded" for d in result["diagnostics"])
    with libchatbackups.parse(output) as written:
        assert result["counts"]["conversation"] == len(written.list("conversation"))


def test_short_writes_do_not_truncate_the_backup(chatgpt_parts):
    class Writer:
        def __init__(self, capacity):
            self.capacity = capacity
            self.data = bytearray()

        def write(self, data):
            part = data[:self.capacity]
            self.data.extend(part)
            return len(part)

    options = libchatbackups.WriteOptions("kelivo", strict=False)
    with libchatbackups.parse(chatgpt_parts) as document:
        plan = libchatbackups.prepare(document, options)
    writer = Writer(113)
    result = libchatbackups.write(plan, writer)
    assert writer.data == result["bytes"]
    assert result["counts"] == plan.counts
    assert result["diagnostics"] == plan.diagnostics
    with pytest.raises(OSError):
        libchatbackups.write(plan, Writer(0))


def test_conversion_callback_can_use_merge_base(chatgpt_parts):
    # Keep the timeout outside Python in case the callback blocks on a Rust lock.
    source = chatgpt_parts.parent / "historical" / "kelivo-json1.zip"
    script = """
import sys
import libchatbackups as lcb

with lcb.parse(sys.argv[1]) as base:
    seen = []
    result = lcb.convert(sys.argv[1], lcb.WriteOptions('kelivo', strict=False),
                         lambda data: seen.append((base.format, data)), base=base)
    assert seen == [('kelivo', result['bytes'])]
    assert result['counts']['conversation'] > 0
"""
    subprocess.run([sys.executable, "-c", script, source], check=True, timeout=15)
