#!/usr/bin/env python3
"""Compare published backup contracts to schemas/upstreams.json without writing files.

Run with Python 3.10+ and an authenticated GitHub CLI (gh auth login or GH_TOKEN).
"""

from __future__ import annotations

import base64
import hashlib
import json
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
from pathlib import Path

LOCK = Path(__file__).resolve().parents[1] / "schemas" / "upstreams.json"
REPOS = {
    "rikkahub": "rikkahub/rikkahub",
    "kelivo": "Chevey339/kelivo",
    "cuplivo": "cuplivo/cuplivo",
}
VERSION = re.compile(
    r"v?[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)
ROOM = re.compile(r"app/schemas/me\.rerere\.rikkahub\.data\.db\.AppDatabase/([0-9]+)\.json")
DRIFT = re.compile(r"drift_schemas/app_database/drift_schema_v[0-9]+\.json")


def api(repo: str, path: str, *, pages: bool = False):
    args = ["gh", "api", "--hostname", "github.com", f"repos/{repo}/{path}"]
    if pages:
        args.extend(["--paginate", "--slurp"])
    return json.loads(subprocess.check_output(args, timeout=120))


def latest_release(repo: str) -> dict:
    # GitHub's /releases/latest ignores prereleases and list order is not publication order.
    candidates = (
        release
        for page in api(repo, "releases?per_page=100", pages=True)
        for release in page
        if not release["draft"] and release["published_at"] and VERSION.fullmatch(release["tag_name"])
    )
    release = max(
        candidates,
        key=lambda row: datetime.fromisoformat(row["published_at"].replace("Z", "+00:00")),
        default=None,
    )
    if release is None:
        raise ValueError("no published version release found")
    return release


def resolve_tag(repo: str, tag: str) -> str:
    obj = api(repo, f"git/ref/tags/{tag}")["object"]
    while obj["type"] == "tag":  # Annotated tags can point to another tag.
        obj = api(repo, f"git/tags/{obj['sha']}")["object"]
    if obj["type"] != "commit":
        raise ValueError(f"tag {tag} points to {obj['type']}, expected a commit")
    return obj["sha"]


def is_schema(product: str, path: str) -> bool:
    if product == "rikkahub":
        match = ROOM.fullmatch(path)
        return match is not None and int(match[1]) >= 24
    return DRIFT.fullmatch(path) is not None


def snapshot(product: str, sources: dict[str, str]) -> dict:
    repo = REPOS[product]
    release = latest_release(repo)
    tag = release["tag_name"]
    sha = resolve_tag(repo, tag)
    # Read the immutable release tree so added schemas and removed files are visible.
    tree = api(repo, f"git/trees/{sha}?recursive=1")
    if tree["truncated"]:
        raise ValueError(f"incomplete Git tree for {sha}")
    blobs = {row["path"]: row["sha"] for row in tree["tree"] if row["type"] == "blob"}
    schemas = sorted(path for path in blobs if is_schema(product, path))
    tracked = sorted(sources.keys() & blobs.keys())

    def digest(path: str) -> str:
        blob = api(repo, f"git/blobs/{blobs[path]}")
        if blob["encoding"] != "base64":
            raise ValueError(f"unexpected Git blob encoding for {path}")
        return hashlib.sha256(base64.b64decode(blob["content"])).hexdigest()

    with ThreadPoolExecutor(max_workers=4) as pool:
        paths = schemas + tracked
        hashes = dict(zip(paths, pool.map(digest, paths)))
    return {
        "repo": release["html_url"].removeprefix("https://github.com/").split("/releases/tag/")[0],
        "tag": tag,
        "sha": sha,
        "published_at": release["published_at"],
        "prerelease": release["prerelease"],
        "schemas": {path: hashes[path] for path in schemas},
        "sources": {path: hashes[path] for path in tracked},
    }


def differences(locked: dict, current: dict) -> list[str]:
    changes = []
    for key in ("repo", "tag", "sha", "published_at", "prerelease"):
        if locked[key] != current[key]:
            changes.append(f"{key}: {locked[key]} -> {current[key]}")
    for group in ("schemas", "sources"):
        before, after = locked[group], current[group]
        for path in sorted(before.keys() | after.keys()):
            if before.get(path) == after.get(path):
                continue
            ref = current if path in after else locked
            url = f"https://github.com/{ref['repo']}/blob/{ref['sha']}/{path}"
            changes.append(f"{group} SHA-256: {before.get(path, 'absent')} -> {after.get(path, 'absent')}\n  {url}")
    return changes


def main() -> int:
    lock = json.loads(LOCK.read_text(encoding="utf-8"))
    if lock.keys() != REPOS.keys():
        print(f"{LOCK} must cover {', '.join(REPOS)}", file=sys.stderr)
        return 2
    status = 0
    for product, repo in REPOS.items():
        locked = lock[product]
        try:
            current = snapshot(product, locked["sources"])
            changes = differences(locked, current)
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as error:
            print(
                f"{product}: refresh failed ({error}). Kept {locked['tag']} at {locked['sha']}.\n"
                f"  https://github.com/{repo}/releases",
                file=sys.stderr,
            )
            status = 2
            continue
        url = f"https://github.com/{current['repo']}"
        print(f"{product}: {url}/releases/tag/{current['tag']} ({current['published_at']})")
        if changes:
            print(f"  {url}/compare/{locked['sha']}...{current['sha']}")
            for change in changes:
                print(f"  {change}")
            status = max(status, 1)
        else:
            print(f"  {current['sha']} matches the lock")
    return status


if __name__ == "__main__":
    sys.exit(main())
