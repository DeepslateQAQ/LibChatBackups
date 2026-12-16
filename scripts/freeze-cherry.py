#!/usr/bin/env python3
"""Freeze Cherry Studio v2.2.8 and its synthetic merge fixture.

Run `python3 scripts/freeze-cherry.py` with Python 3.12+, Node 24, npm and gh.
Use --archive to supply the pinned GitHub API tarball. Use --fixture-only to
regenerate just the synthetic ZIP offline with Python and FTS5-enabled SQLite.
This command never launches Electron or opens an installed application profile.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import sqlite3
import subprocess
import tarfile
import tempfile
import zipfile
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RESOURCES = ROOT / "schemas" / "cherry-studio"
FIXTURE = ROOT / "tests" / "fixtures" / "cherry-base.zip"
REPO = "CherryHQ/cherry-studio"
COMMIT = "c7f224673d6e9e1e56344232308daee827d8091b"
TARBALL_SHA256 = "55139cad7953e7c856fe0b70182330bc52dbd11bfddc89c8e885519d2fa5e21c"
COMMIT_TIME = datetime(2026, 12, 10, 5, 35, 4, tzinfo=timezone.utc)
EPOCH_MS = int(COMMIT_TIME.timestamp()) * 1000

# Application dependencies use the release's pnpm-lock.yaml resolutions. Babel
# loads the seeders directly from source without building the Electron application.
PACKAGES = (
    "better-sqlite3@13.0.3", "drizzle-orm@0.44.7", "es-toolkit@1.49.0",
    "fractional-indexing@3.2.0", "semver@7.7.1", "uuid@13.0.0", "zod@4.6.6",
    "@babel/core@7.28.5", "@babel/plugin-transform-typescript@7.28.5",
    "@babel/plugin-transform-modules-commonjs@7.28.6",
)


def source_tree(work: Path, archive: Path | None) -> Path:
    if archive is None:
        archive = work / "source.tar.gz"
        with archive.open("wb") as output:
            subprocess.run(["gh", "api", f"repos/{REPO}/tarball/{COMMIT}"], stdout=output, check=True)
    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != TARBALL_SHA256:
            raise ValueError("Unexpected Cherry Studio archive digest. Inspect the release before executing it.")
    with tarfile.open(archive, "r:gz") as bundle:
        bundle.extractall(work, filter="data")
        return work / bundle.getnames()[0]


def freeze(work: Path, archive: Path | None) -> Path:
    src = source_tree(work, archive)
    out = work / "cherry-studio"
    out.mkdir()
    subprocess.run(
        ["npm", "install", "--prefix", str(work), "--ignore-scripts", "--no-audit", "--no-fund", *PACKAGES],
        cwd=work, check=True,
    )
    subprocess.run(
        ["node", Path(__file__).with_suffix(".cjs"), src, out, str(EPOCH_MS)], cwd=work, check=True,
    )

    folder = src / "migrations/sqlite-drizzle"
    migrations = out / "migrations"
    (migrations / "meta").mkdir(parents=True)
    journal = folder / "meta/_journal.json"
    shutil.copyfile(journal, migrations / "meta/_journal.json")
    chain = []
    for item in json.loads(journal.read_bytes())["entries"]:
        tag = item["tag"]
        sql = (folder / f"{tag}.sql").read_bytes()
        (migrations / f"{tag}.sql").write_bytes(sql)
        chain.append({"tag": tag, "hash": hashlib.sha256(sql).hexdigest(), "created_at": item["when"]})

    # Only 0042 had earlier published SQL revisions. Use the same ordered
    # allowlist as src/main/data/db/restore/appliedChain.ts in this release.
    chain[42]["earlier_hashes"] = [
        "9d6f8519588650f63310279138a9733d2ad03c4361c323fc50168f6d199bc9c6",
        "e08d0b24a0baed5af792929261ba48a96c356b444da5f6c794e69ec2434bb905",
    ]
    (out / "migrations.json").write_bytes((json.dumps(chain, indent=2) + "\n").encode())
    shutil.copyfile(src / "LICENSE", out / "LICENSE")
    shutil.copyfile(src / "packages/provider-registry/LICENSE", out / "LICENSE-provider-registry")
    source = {
        "repo": f"https://github.com/{REPO}",
        "tag": "v2.2.8",
        "commit": COMMIT,
        "archive_sha256": TARBALL_SHA256,
        "license": "AGPL-3.0",
        "provider_registry_license": "MIT",
        "generator": "scripts/freeze-cherry.py",
        "migrations": "migrations/sqlite-drizzle",
        "init": "src/main/data/db/DbService.ts",
        "runner": "src/main/data/db/runMigrations.ts",
        "custom_sql": "src/main/data/db/customSqls.ts",
        "seeds": "src/main/data/db/seeding/seederRegistry.ts",
        "compatible_revisions": "src/main/data/db/restore/appliedChain.ts",
        "profile": "en-US, fixed clock and UUIDs, no welcome topic, agent sessions or system workspaces",
    }
    (out / "source.json").write_bytes((json.dumps(source, indent=2) + "\n").encode())
    return out


def make_fixture(work: Path, resources: Path) -> None:
    database = work / "cherrystudio.sqlite"
    shutil.copyfile(resources / "empty.sqlite", database)
    with closing(sqlite3.connect(database)) as db, db:
        db.execute("PRAGMA foreign_keys = ON")
        assistant_id, = db.execute("SELECT id FROM assistant").fetchone()
        db.execute(
            """INSERT INTO topic(id,name,is_name_manually_edited,assistant_id,active_node_id,
                                 order_key,last_activity_at,created_at,updated_at)
               VALUES('base-only','base-only',1,?,'base-answer','a0',?,?,?)""",
            (assistant_id, EPOCH_MS + 2, EPOCH_MS, EPOCH_MS + 2),
        )
        messages = [
            ("base-root", None, "root", None),
            ("base-question", "base-root", "user", "Which topic was here before the import?"),
            ("base-answer", "base-question", "assistant", "The original topic is base-only."),
        ]
        for i, (message_id, parent, role, text) in enumerate(messages):
            parts = [{"type": "text", "text": text}] if text else []
            db.execute(
                """INSERT INTO message(id,parent_id,topic_id,role,data,status,created_at,updated_at)
                   VALUES(?,?,'base-only',?,?,'success',?,?)""",
                (message_id, parent, role, json.dumps({"parts": parts}), EPOCH_MS + i, EPOCH_MS + i),
            )
        db.execute(
            "UPDATE preference SET value=?,updated_at=? WHERE scope='default' AND key='ui.theme_mode'",
            (json.dumps("dark"), EPOCH_MS + 3),
        )

    metadata = {
        "version": 7, "timestamp": EPOCH_MS + 4, "appName": "Cherry Studio", "appVersion": "2.2.8",
        "platform": "linux", "arch": "x64",
        "resources": {
            "database": False, "cache": True, "indexedDB": False,
            "localStorage": False, "appClaude": False, "data": True,
        },
    }
    members = {
        "metadata.json": json.dumps(metadata).encode(),
        "cache.json": b"{}",
        "Data/cherrystudio.sqlite": database.read_bytes(),
    }
    with zipfile.ZipFile(work / FIXTURE.name, "w") as package:
        for name, data in members.items():
            info = zipfile.ZipInfo(name, COMMIT_TIME.timetuple()[:6])
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            package.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--archive", type=Path, help="use the GitHub API source tarball from disk")
    mode.add_argument("--fixture-only", action="store_true", help="use the frozen database offline")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cherry-freeze-") as temporary:
        work = Path(temporary).resolve()
        resources = RESOURCES if args.fixture_only else freeze(work, args.archive)
        make_fixture(work, resources)
        if not args.fixture_only:
            shutil.copytree(resources, RESOURCES, dirs_exist_ok=True)
        FIXTURE.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(work / FIXTURE.name, FIXTURE)


if __name__ == "__main__":
    main()
