"""Offline regressions for the scheduled GitHub release check."""

from __future__ import annotations

import base64
import hashlib
import importlib.util
import json
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "check-upstreams.py"
spec = importlib.util.spec_from_file_location("check_upstreams", SCRIPT)
assert spec and spec.loader
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

REPO = "cuplivo/cuplivo"
TAG = "v6.0.0"
COMMIT = "a" * 40
PUBLISHED = "2026-12-12T15:47:19Z"
SCHEMA = "drift_schemas/app_database/drift_schema_v8.json"
SOURCE = "lib/core/services/backup/data_sync.dart"


def _release(tag, published, *, draft=False, prerelease=False):
    return {
        "tag_name": tag,
        "published_at": published,
        "draft": draft,
        "prerelease": prerelease,
        "html_url": f"https://github.com/{REPO}/releases/tag/{tag}",
    }


@pytest.fixture
def github(monkeypatch, tmp_path):
    # The newest published version is a prerelease on the second page. Its tag
    # resolves through an annotated tag, independently of target_commitish.
    schema = b'{"version":8}\n'
    source = b"// synthetic\r\n"
    lock = {
        "repo": REPO,
        "tag": TAG,
        "sha": COMMIT,
        "published_at": PUBLISHED,
        "prerelease": True,
        "schemas": {SCHEMA: hashlib.sha256(schema).hexdigest()},
        "sources": {SOURCE: hashlib.sha256(source).hexdigest()},
    }
    monkeypatch.setattr(check, "REPOS", {"cuplivo": REPO})
    monkeypatch.setattr(check, "LOCK", tmp_path / "upstreams.json")
    check.LOCK.write_text(json.dumps({"cuplivo": lock}), encoding="utf-8")

    replies = {
        "releases?per_page=100": [
            [
                _release("nightly", "2026-12-15T00:00:00Z"),
                _release("v7.0.0", "2026-12-14T00:00:00Z", draft=True),
                _release("v7.0.1", None),
                _release("v5.1.0", "2026-12-06T17:58:55Z"),
            ],
            [
                _release(TAG, PUBLISHED, prerelease=True),
                _release("v6.0.0-rc.2", "2026-12-09T17:58:55Z", prerelease=True),
            ],
        ],
        f"git/ref/tags/{TAG}": {"object": {"type": "tag", "sha": "annotated"}},
        "git/tags/annotated": {"object": {"type": "commit", "sha": COMMIT}},
        f"git/trees/{COMMIT}?recursive=1": {
            "truncated": False,
            "tree": [
                {"type": "blob", "path": SCHEMA, "sha": "schema"},
                {"type": "blob", "path": SOURCE, "sha": "source"},
                {"type": "blob", "path": "other.json", "sha": "unrelated"},
            ],
        },
        "git/blobs/schema": {"encoding": "base64", "content": base64.b64encode(schema).decode()},
        "git/blobs/source": {"encoding": "base64", "content": base64.b64encode(source).decode()},
    }

    def answer(args, *, timeout):
        assert args[:4] == ["gh", "api", "--hostname", "github.com"]
        endpoint = args[4].removeprefix(f"repos/{REPO}/")
        if endpoint.startswith("releases?"):
            assert "--paginate" in args and "--slurp" in args
        result = replies[endpoint]
        if isinstance(result, Exception):
            raise result
        return json.dumps(result).encode()

    monkeypatch.setattr(check.subprocess, "check_output", answer)
    return replies


def test_latest_published_prerelease_matches(github, capsys):
    assert check.main() == 0
    out = capsys.readouterr().out
    assert f"https://github.com/{REPO}/releases/tag/{TAG}" in out
    assert COMMIT in out


def test_new_product_release_and_lightweight_tag(github, capsys):
    new_tag = "6.1.0-beta.1+build.5"
    github["releases?per_page=100"][0].append(
        _release(new_tag, "2026-12-13T00:00:00Z", prerelease=True)
    )
    github[f"git/ref/tags/{new_tag}"] = {"object": {"type": "commit", "sha": COMMIT}}
    assert check.main() == 1
    assert f"tag: {TAG} -> {new_tag}" in capsys.readouterr().out


@pytest.mark.parametrize("group,path", [("schemas", SCHEMA), ("sources", SOURCE)])
def test_changed_locked_hash_is_reported_without_rewriting(github, group, path, capsys):
    lock = json.loads(check.LOCK.read_bytes())
    expected = lock["cuplivo"][group][path]
    lock["cuplivo"][group][path] = "0" * 64
    original = json.dumps(lock).encode()
    check.LOCK.write_bytes(original)
    assert check.main() == 1
    output = capsys.readouterr().out
    assert f"{'0' * 64} -> {expected}" in output
    assert f"https://github.com/{REPO}/blob/{COMMIT}/{path}" in output
    assert check.LOCK.read_bytes() == original


def test_new_schema_and_removed_source(github, capsys):
    tree = github[f"git/trees/{COMMIT}?recursive=1"]["tree"]
    tree.remove(next(row for row in tree if row["path"] == SOURCE))
    added = "drift_schemas/app_database/drift_schema_v9.json"
    tree.append({"type": "blob", "path": added, "sha": "schema"})
    assert check.main() == 1
    out = capsys.readouterr().out
    assert added in out and "absent ->" in out
    assert SOURCE in out and "-> absent" in out


@pytest.mark.parametrize("failure", ["offline", "no-release", "truncated"])
def test_failed_refresh_keeps_pins_and_fails(github, failure, capsys):
    before = check.LOCK.read_bytes()
    if failure == "offline":
        github["git/blobs/source"] = subprocess.CalledProcessError(1, "gh")
    elif failure == "no-release":
        github["releases?per_page=100"] = [[_release("nightly", PUBLISHED)]]
    else:
        github[f"git/trees/{COMMIT}?recursive=1"]["truncated"] = True
    assert check.main() == 2
    captured = capsys.readouterr()
    assert "refresh failed" in captured.err and COMMIT in captured.err
    assert "matches the lock" not in captured.out
    assert check.LOCK.read_bytes() == before


def test_release_identity_comparison():
    lock = json.loads(check.LOCK.read_bytes())["rikkahub"]
    for key, changed in {
        "repo": "new/name",
        "tag": "other",
        "sha": "0" * 40,
        "published_at": "2000-01-01T00:00:00Z",
        "prerelease": not lock["prerelease"],
    }.items():
        assert check.differences(lock, {**lock, key: changed}) == [f"{key}: {lock[key]} -> {changed}"]


def test_all_frozen_schemas_match_release_hashes():
    root = check.LOCK.parent
    lock = json.loads(check.LOCK.read_bytes())
    assert lock.keys() == {"rikkahub", "kelivo", "cuplivo"}
    for product, pin in lock.items():
        for upstream, expected in pin["schemas"].items():
            assert check.is_schema(product, upstream)
            if product == "rikkahub":
                local = root / product / f"room_{Path(upstream).name}"
            else:
                version = int(Path(upstream).stem.removeprefix("drift_schema_v"))
                folder = "kelivo" if version <= 3 else product
                local = root / folder / f"drift_{version}.json"
            assert hashlib.sha256(local.read_bytes()).hexdigest() == expected, local
