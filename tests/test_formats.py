"""Schema, detection, migration and projection behavior through the public API."""

from __future__ import annotations

import hashlib
import json
import sqlite3
import uuid
import zipfile
from dataclasses import dataclass
from pathlib import Path

import libchatbackups
import pytest

from backup_fixtures import (
    ANSWER_V2,
    ASSISTANT,
    CONV1,
    CONV2,
    KASSISTANT,
    KMSG_A2,
    KPROVIDER,
    MODEL,
    NODE1,
    PROVIDER,
    RH_ASSISTANT,
    make_backup,
    read_observables,
)

Error = libchatbackups.LibChatBackupsError

ROOM_VERSIONS = tuple(range(24, 36))
DRIFT_VERSIONS = (1, 2, 3, 5, 6, 7, 8, 9)
ROOM_LATEST = 35
ROOM_LEGACY = 24
KELIVO_DRIFT = 9
# room_master_table row 42 for Room 35 in RikkaHub 3.4.0.
ROOM_IDENTITY = "37b2c7f9be2f1c2ee4bb9841212d328e"


@dataclass(frozen=True)
class Converted:
    path: Path
    diagnostics: list[dict]
    counts: dict

    @property
    def codes(self) -> set[str]:
        return {item["code"] for item in self.diagnostics}

    @property
    def categories(self) -> set[str]:
        return {item["category"] for item in self.diagnostics}

    @property
    def details(self) -> str:
        return " ".join(item["detail"] for item in self.diagnostics)

    @property
    def losses(self) -> list[dict]:
        return [item for item in self.diagnostics
                if item["severity"] == "loss"]


def _convert(source: Path, fmt: str, *, legacy: bool = False,
             strict: bool = False, tmp_path: Path) -> Converted:
    document = libchatbackups.parse(source)
    try:
        options = libchatbackups.WriteOptions(
            format=fmt, legacy=legacy, strict=strict)
        plan = libchatbackups.prepare(document, options)
        try:
            out = Path(tmp_path) / f"out-{fmt}-{int(legacy)}.zip"
            libchatbackups.write(plan, out)
            return Converted(out, list(plan.diagnostics), dict(plan.counts))
        finally:
            plan.close()
    finally:
        document.close()


def _write_zip(path: Path, members: dict[str, bytes]) -> Path:
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as zf:
        for name, data in members.items():
            zf.writestr(name, data)
    return path


def _members(path: Path) -> dict[str, bytes]:
    with zipfile.ZipFile(path) as zf:
        return {name: zf.read(name) for name in zf.namelist()}


def _payload_db(zip_path: Path, tmp_path: Path) -> Path:
    """Unpack the produced database so plain sqlite3 can inspect it."""
    with zipfile.ZipFile(zip_path) as zf:
        for name in ("rikka_hub.db", "database/kelivo.db"):
            if name in zf.namelist():
                db = Path(tmp_path) / f"{zip_path.stem}-{name.split('/')[-1]}"
                db.write_bytes(zf.read(name))
                return db
    raise AssertionError(f"no database in {zip_path.name}")


def _settings_of(zip_path: Path) -> dict:
    with zipfile.ZipFile(zip_path) as zf:
        return json.loads(zf.read("settings.json"))


def _kelivenc_header(version: int, size: int = 0) -> bytes:
    return (b"KELIVENC" + bytes([version]) + bytes(16) + bytes(8)
            + size.to_bytes(8, "big"))


# ---------------------------------------------------------------------------
# Schemas
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("version", ROOM_VERSIONS)
def test_room_schema_creation_roundtrip(tmp_path, version):
    source = make_backup(tmp_path / f"room-{version}.zip", app="rikkahub",
                         kind="rh", version=version)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute("PRAGMA user_version").fetchone()[0] == ROOM_LATEST
        identity = con.execute(
            "SELECT identity_hash FROM room_master_table WHERE id = 42"
        ).fetchone()[0]
        assert identity == ROOM_IDENTITY
        assert con.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        assert con.execute("PRAGMA foreign_key_check").fetchall() == []
    finally:
        con.close()
    assert result.counts["conversation"] == 2
    assert result.counts["message"] == 6
    view = read_observables(result.path)
    assert (view["conversations"], view["messages"]) == (2, 6)
    assert view["selected_text"] == ANSWER_V2


@pytest.mark.parametrize("schema_version", DRIFT_VERSIONS)
def test_drift_schema_creation_roundtrip(tmp_path, schema_version):
    archive_version = 2 if schema_version < 3 else 3
    source = make_backup(tmp_path / f"drift-{schema_version}.zip",
                         app="kelivo", kind="native",
                         version=archive_version,
                         schema_version=schema_version)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute("PRAGMA user_version").fetchone()[0] == KELIVO_DRIFT
        assert con.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        assert con.execute("PRAGMA foreign_key_check").fetchall() == []
    finally:
        con.close()
    view = read_observables(result.path)
    assert view["manifest_ok"] is True
    assert (view["conversations"], view["messages"]) == (2, 6)
    assert view["selected_text"] == ANSWER_V2


def test_room_validation_rejects_unknown_schema(tmp_path):
    source = make_backup(tmp_path / "unknown-source.zip", app="rikkahub",
                         kind="rh", version=31)
    members = _members(source)
    db = _payload_db(source, tmp_path)
    con = sqlite3.connect(db)
    con.execute("PRAGMA user_version = 99")
    con.commit()
    con.close()
    members["rikka_hub.db"] = db.read_bytes()
    broken = _write_zip(tmp_path / "unknown.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(broken)
    assert caught.value.code == "format.unsupported_version"


# ---------------------------------------------------------------------------
# Detection and validation
# ---------------------------------------------------------------------------

def test_detect_mutually_exclusive_markers(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    members = _members(source)
    members["chats.json"] = b"{}"
    both = _write_zip(tmp_path / "both.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(both)
    assert caught.value.code == "format.ambiguous"


def test_unknown_settings_only_is_not_corruption(tmp_path):
    source = _write_zip(tmp_path / "bare.zip", {"settings.json": b"{}"})
    with pytest.raises(Error) as caught:
        libchatbackups.parse(source)
    assert caught.value.code == "format.unknown"


def test_encrypted_backup_requires_password(tmp_path):
    locked = tmp_path / "locked.kbackup"
    locked.write_bytes(_kelivenc_header(3) + bytes(16))
    hits = libchatbackups.detect(locked)
    assert any(item["requires_password"] for item in hits)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(locked)
    assert caught.value.code == "password.required"
    options = libchatbackups.ParseOptions(password="wrong-password")
    with pytest.raises(Error) as caught:
        libchatbackups.parse(locked, options)
    assert caught.value.code == "password.invalid_or_corrupt"


def test_unsupported_encryption_version_is_rejected(tmp_path):
    locked = tmp_path / "v1.kbackup"
    locked.write_bytes(_kelivenc_header(1) + bytes(16))
    with pytest.raises(Error) as caught:
        libchatbackups.parse(locked)
    assert caught.value.code == "format.unsupported_version"


def test_duplicate_and_absolute_entries_rejected(tmp_path):
    duplicate = tmp_path / "dup.zip"
    with zipfile.ZipFile(duplicate, "w") as zf:
        zf.writestr("settings.json", "{}")
        zf.writestr("same.txt", "a")
        zf.writestr("same.txt", "b")
    with pytest.raises(Error) as caught:
        libchatbackups.parse(duplicate)
    assert caught.value.code == "archive.duplicate"
    absolute = _write_zip(tmp_path / "abs.zip", {
        "settings.json": b"{}", "/etc/passwd": b"x"})
    with pytest.raises(Error) as caught:
        libchatbackups.parse(absolute)
    assert caught.value.code == "archive.unsafe_path"


def test_wal_without_database_is_rejected(tmp_path):
    source = _write_zip(tmp_path / "wal.zip", {
        "rikka_hub-wal": b"", "settings.json": b"{}"})
    with pytest.raises(Error) as caught:
        libchatbackups.parse(source)
    assert caught.value.code == "input.conflict"


def test_rh_wal_transaction_is_imported(tmp_path):
    source = make_backup(tmp_path / "rh31.zip", app="rikkahub", kind="rh",
                         version=31)
    members = _members(source)
    db = tmp_path / "rikka_hub.db"
    db.write_bytes(members["rikka_hub.db"])
    wal_conversation = "88888888-8888-4888-8888-888888888881"
    wal_node = "88888888-8888-4888-8888-888888888882"
    con = sqlite3.connect(db)
    con.execute("PRAGMA journal_mode=WAL")
    con.execute("PRAGMA wal_autocheckpoint=0")
    con.execute(
        "INSERT INTO ConversationEntity (id,assistant_id,title,nodes,"
        "create_at,update_at) VALUES (?,?,?,?,?,?)",
        (wal_conversation, RH_ASSISTANT, "wal", "[]", 1, 2))
    con.execute(
        "INSERT INTO message_node (id,conversation_id,node_index,messages,"
        "select_index) VALUES (?,?,?,?,?)",
        (wal_node, wal_conversation, 0, json.dumps([{
            "id": "88888888-8888-4888-8888-888888888883", "role": "user",
            "parts": [{"type": "text", "text": "wal-visible"}],
            "annotations": [], "createdAt": "2026-01-01T00:00:00.000",
            "finishedAt": None, "modelId": None, "usage": None,
            "translation": None}]), 0))
    con.commit()
    main = db.read_bytes()
    wal = Path(str(db) + "-wal").read_bytes()
    con.close()
    assert b"wal-visible" not in main
    members["rikka_hub.db"] = main
    members["rikka_hub-wal"] = wal
    backed = _write_zip(tmp_path / "wal-backed.zip", members)
    result = _convert(backed, "rikkahub", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert (view["conversations"], view["messages"]) == (3, 7)


def test_simple_tokenizer_source_reads_ordinary_tables(tmp_path):
    source = make_backup(tmp_path / "simple-source.zip", app="rikkahub",
                         kind="rh", version=31)
    members = _members(source)
    db = tmp_path / "rikka_hub.db"
    db.write_bytes(members["rikka_hub.db"])
    con = sqlite3.connect(db)
    con.execute("PRAGMA writable_schema=ON")
    con.execute("UPDATE sqlite_master SET sql=replace(sql,'unicode61','simple')"
                " WHERE name='message_fts'")
    con.execute("PRAGMA writable_schema=OFF")
    con.commit()
    con.close()
    members["rikka_hub.db"] = db.read_bytes()
    simple = _write_zip(tmp_path / "simple.zip", members)
    result = _convert(simple, "rikkahub", tmp_path=tmp_path)
    out_db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(out_db)
    try:
        assert con.execute(
            "SELECT COUNT(*) FROM ConversationEntity").fetchone()[0] == 2
        fts_sql = con.execute(
            "SELECT sql FROM sqlite_master WHERE name='message_fts'"
        ).fetchone()[0]
    finally:
        con.close()
    uses_simple = "tokenize = 'simple'" in fts_sql
    assert uses_simple or "unicode61" in fts_sql
    assert ("search_tokenizer_changed" in result.codes) == (not uses_simple)


@pytest.mark.parametrize("app,version,build", [
    ("kelivo", 3, "1.3.10+95"),
    ("cuplivo", 3, "6.1.0+16"),
    ("cuplivo", 4, "6.1.0+16"),
])
def test_current_producer_without_database_evidence(tmp_path, app, version, build):
    source = make_backup(tmp_path / "settings.zip", app=app, kind="native",
                         version=version, schema_version=8, settings_only=True)
    members = _members(source)
    manifest = json.loads(members["manifest.json"])
    manifest["appVersion"] = build
    members["manifest.json"] = json.dumps(manifest).encode()
    current = _write_zip(tmp_path / "current.zip", members)
    assert [hit["id"] for hit in libchatbackups.detect(current)] == [app]
    doc = libchatbackups.parse(current)
    try:
        assert doc.format == app
    finally:
        doc.close()


def test_cuplivo_restore_discards_local_history_but_keeps_portable_meta(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="cuplivo", kind="native",
                         version=4, schema_version=8)
    members = _members(source)
    name = "database/kelivo.db"
    db = _payload_db(source, tmp_path)
    private = {"business_user_written_keys_v1", "business_user_written_keys_seeded_v1",
               "creation_received_batch_v1:batch-a", "creation_received_batch_v1:batch-b"}
    portable = "creation_received_batch_v1_extra"
    with sqlite3.connect(db) as con:
        con.executemany("INSERT INTO chat_storage_meta_rows (key,value) VALUES (?,?)",
                        [(key, "device") for key in private | {portable}])
    con.close()
    members[name] = db.read_bytes()
    manifest = json.loads(members["manifest.json"])
    manifest["appVersion"] = "6.1.0+16"
    manifest["entries"][name] = {"bytes": len(members[name]),
                                 "sha256": hashlib.sha256(members[name]).hexdigest()}
    members["manifest.json"] = json.dumps(manifest).encode()
    stale = _write_zip(tmp_path / "stale.zip", members)
    result = _convert(stale, "cuplivo", tmp_path=tmp_path)
    con = sqlite3.connect(_payload_db(result.path, tmp_path))
    try:
        rows = dict(con.execute("SELECT key, value FROM chat_storage_meta_rows"))
        assert private.isdisjoint(rows)
        assert rows[portable] == "device"
    finally:
        con.close()


def test_manifest_hash_mismatch_rejected(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    # Replace the database with different bytes without updating the manifest.
    members = _members(source)
    members["database/kelivo.db"] = members["database/kelivo.db"] + b"\x00"
    broken = _write_zip(tmp_path / "broken.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(broken)
    assert caught.value.code == "input.invalid"
    assert "SHA-256" in caught.value.message


def test_manifest_counts_must_match_database(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    members = _members(source)
    manifest = json.loads(members.pop("manifest.json"))
    manifest["database"]["messageCount"] = 99
    members["manifest.json"] = json.dumps(manifest).encode()
    broken = _write_zip(tmp_path / "bad-count.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(broken)
    assert caught.value.code == "input.invalid"
    assert "counts" in caught.value.message


# ---------------------------------------------------------------------------
# RikkaHub native migrations
# ---------------------------------------------------------------------------

def test_rh_database_without_settings_is_kept(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    members = _members(source)
    members.pop("settings.json")
    chat_only = _write_zip(tmp_path / "chat-only.zip", members)
    result = _convert(chat_only, "rikkahub", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
    assert "settings.json" not in names
    view = read_observables(result.path)
    assert view["settings_present"] is False
    assert view["schema_version"] == ROOM_LATEST
    assert (view["conversations"], view["messages"]) == (2, 6)


def test_rh_24_to_35_migrates_memory_usage_and_consolidation(tmp_path):
    source = make_backup(tmp_path / "rh24.zip", app="rikkahub", kind="rh",
                         version=24)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["schema_version"] == ROOM_LATEST
    assert "/profile.md" in view["memory_paths"]
    assert "CHAT" in view["usage_sources"]
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        consolidation = con.execute(
            "SELECT conversation_id, consolidated_at FROM memory_consolidation"
        ).fetchall()
        assert (CONV1, 5000) in consolidation
        assert (CONV2, 9000) in consolidation
        profile = con.execute(
            "SELECT content FROM memory_file WHERE path='/profile.md'"
        ).fetchone()[0]
        assert profile.startswith("---\nname: profile")
        assert "- [stated] legacy memory one" in profile
    finally:
        con.close()
    assert "usage_history_reconstructed" in result.codes


def test_rh_35_to_24_downgrades_and_reports(tmp_path):
    source = make_backup(tmp_path / "rh35.zip", app="rikkahub", kind="rh",
                         version=ROOM_LATEST)
    result = _convert(source, "rikkahub", legacy=True, tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["schema_version"] == ROOM_LEGACY
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
    assert not any(name.startswith("media_creation/") for name in names)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        memory = con.execute("SELECT content FROM MemoryEntity").fetchall()
        assert any("profile text" in row[0] for row in memory)
        tables = {row[0] for row in con.execute(
            "SELECT name FROM sqlite_master WHERE type='table'")}
        assert "memory_file" not in tables
        assert "usage_record" not in tables
    finally:
        con.close()
    assert "unsupported_data" in result.codes
    assert {"media_creation_record", "translation_history",
            "usage_record"} <= result.categories


def test_rh_native_roundtrip_preserves_all_entities(tmp_path):
    source = make_backup(tmp_path / "rh35.zip", app="rikkahub", kind="rh",
                         version=ROOM_LATEST)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = set(zf.namelist())
    assert "media_creation/fixture.png" in names
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute("SELECT COUNT(*) FROM favorites").fetchone()[0] == 1
        assert con.execute(
            "SELECT COUNT(*) FROM conversation_folder").fetchone()[0] == 1
        assert con.execute("SELECT COUNT(*) FROM usage_record").fetchone()[0] == 2
        assert con.execute(
            "SELECT COUNT(*) FROM media_creation_record").fetchone()[0] == 1
        assert con.execute(
            "SELECT COUNT(*) FROM translation_history").fetchone()[0] == 1
        assert con.execute(
            "SELECT COUNT(*) FROM workspaces").fetchone()[0] == 1
        paths = {row[0] for row in con.execute("SELECT path FROM memory_file")}
        assert "/topics/project.md" in paths and "/global.md" in paths
        node = con.execute(
            "SELECT messages, select_index FROM message_node WHERE id=?",
            (NODE1,)).fetchone()
        messages = json.loads(node[0])
        assert messages[node[1]]["parts"][1]["text"] == ANSWER_V2
        assert len(messages) == 3
        assert [message["parts"][0]["text"] for message in (messages[0], messages[2])] == [
            "answer-v0", "answer-v5"]
    finally:
        con.close()


# ---------------------------------------------------------------------------
# Historical selection dialects
# ---------------------------------------------------------------------------

def test_json1_ordinal_selection(tmp_path):
    source = make_backup(tmp_path / "json1.zip", app="kelivo", kind="json",
                         version=1)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    assert read_observables(result.path)["selected_text"] == ANSWER_V2


def test_json2_actual_selection(tmp_path):
    source = make_backup(tmp_path / "json2.zip", app="cuplivo", kind="json",
                         version=2)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    assert read_observables(result.path)["selected_text"] == ANSWER_V2


def test_ambiguous_single_token_selection_is_rejected(tmp_path):
    messages = []
    for version, text in ((0, "v0"), (2, "v2"), (5, "v5")):
        messages.append({
            "id": f"m{version}", "role": "assistant", "content": text,
            "timestamp": "2026-01-01T00:00:00.000", "modelId": None,
            "providerId": None, "totalTokens": None, "conversationId": "c1",
            "isStreaming": False, "reasoningText": None,
            "reasoningStartAt": None, "reasoningFinishedAt": None,
            "translation": None, "reasoningSegmentsJson": None,
            "groupId": "g1", "subgroupId": None, "version": version,
            "promptTokens": None, "completionTokens": None,
            "cachedTokens": None, "durationMs": None, "isPreset": False,
            "speakerAssistantId": None,
        })
    document = {
        "version": 1,
        "conversations": [{
            "id": "c1", "title": "T",
            "createdAt": "2026-01-01T00:00:00.000",
            "updatedAt": "2026-01-01T00:00:01.000",
            "messageIds": ["m0", "m2", "m5"], "isPinned": False,
            "mcpServerIds": [], "assistantId": None, "truncateIndex": -1,
            "versionSelections": {"g1": 2}, "summary": None,
            "lastSummarizedMessageCount": 0, "chatSuggestions": [],
            "conversationKind": "normal",
        }],
        "messages": messages, "toolEvents": {}, "geminiThoughtSigs": {},
        "groupChats": [], "groupMembers": [],
    }
    source = _write_zip(tmp_path / "ambiguous.zip", {
        "settings.json": json.dumps({"theme_v1": "dark"}).encode(),
        "chats.json": json.dumps(document).encode(),
    })
    with pytest.raises(Error) as caught:
        libchatbackups.parse(source)
    assert caught.value.code == "format.ambiguous"


def test_json1_projection_keeps_a_sparse_last_revision_selected(tmp_path):
    source = make_backup(tmp_path / "json2.zip", app="cuplivo", kind="json", version=2)
    members = _members(source)
    doc = json.loads(members["chats.json"])
    doc["conversations"][0]["versionSelections"] = {"k-group-1": 5}
    members["chats.json"] = json.dumps(doc).encode()
    source = _write_zip(tmp_path / "sparse.zip", members)
    result = _convert(source, "kelivo", legacy=True, tmp_path=tmp_path)
    assert read_observables(result.path)["selected_text"] == "answer-v5"
    assert "revision numbers" in result.categories
    restored = _convert(result.path, "kelivo", tmp_path=tmp_path)
    assert read_observables(restored.path)["selected_text"] == "answer-v5"


def test_legacy_conversion_rejects_another_conversations_message(tmp_path):
    source = make_backup(tmp_path / "json1.zip", app="kelivo", kind="json", version=1)
    members = _members(source)
    doc = json.loads(members["chats.json"])
    doc["conversations"][1]["messageIds"].append(KMSG_A2)
    members["chats.json"] = json.dumps(doc).encode()
    with pytest.raises(Error) as caught:
        libchatbackups.parse(_write_zip(tmp_path / "wrong-owner.zip", members))
    assert caught.value.code == "input.conflict"


def test_kelivo_request_usage_and_subagent_models_round_trip(tmp_path):
    source = make_backup(tmp_path / "legacy.zip", app="kelivo", kind="json", version=1)
    members = _members(source)
    chats = json.loads(members["chats.json"])
    message = next(row for row in chats["messages"] if row["id"] == KMSG_A2)
    requests = [
        {"promptTokens": 2, "completionTokens": 2, "cachedTokens": 1, "totalTokens": 4},
        {"promptTokens": 1, "completionTokens": 2, "cachedTokens": 0, "totalTokens": 3},
    ]
    message.update(promptTokens=3, completionTokens=4, cachedTokens=1, totalTokens=7,
                   requestCount=2, requestUsages=requests, finishUsage=requests[-1])
    members["chats.json"] = json.dumps(chats).encode()
    routes = [[KPROVIDER, "gpt-x"], [KPROVIDER, "vendor::model"]]
    settings = json.loads(members["settings.json"])
    settings["subagent_models_v1"] = json.dumps(routes)
    members["settings.json"] = json.dumps(settings).encode()
    updated = _write_zip(tmp_path / "with-requests.zip", members)

    native = _convert(updated, "kelivo", tmp_path=tmp_path)
    con = sqlite3.connect(_payload_db(native.path, tmp_path))
    try:
        extras, total = con.execute(
            "SELECT extras_json, total_tokens FROM message_rows WHERE id=?", (KMSG_A2,)
        ).fetchone()
    finally:
        con.close()
    assert total == 7
    assert json.loads(extras)["tokens.byRequest"] == requests
    assert json.loads(_settings_of(native.path)["subagent_models_v1"]) == routes

    legacy = _convert(native.path, "kelivo", legacy=True, tmp_path=tmp_path)
    restored = json.loads(_members(legacy.path)["chats.json"])
    reply = next(row for row in restored["messages"] if row["id"] == KMSG_A2)
    assert reply["requestUsages"] == requests
    assert reply["requestCount"] == 2
    assert reply["finishUsage"] == requests[-1]
    assert reply["totalTokens"] == 7
    assert json.loads(_settings_of(legacy.path)["subagent_models_v1"]) == routes


def test_legacy_cuplivo_ledger_and_wire_fields(tmp_path):
    source = make_backup(tmp_path / "source.zip", app="kelivo", kind="native",
                         version=3, schema_version=3)
    legacy = _convert(source, "cuplivo", legacy=True, tmp_path=tmp_path)
    members = _members(legacy.path)
    doc = json.loads(members["chats.json"])
    assert "deleted.json" not in doc
    assert doc["conversations"][0]["chatModelProvider"] == KPROVIDER
    assert doc["conversations"][0]["chatModelId"] == "gpt-x"
    by_id = {row["id"]: row for row in doc["messages"]}
    assert by_id[KMSG_A2]["finishUsage"]["completionTokens"] == 2
    assert by_id[KMSG_A2]["timestamp"].endswith(".000002Z")
    assert all("_marker" not in part for part in by_id["k-a2b"]["parts"])
    ledger = json.loads(members["deleted.json"])
    ledger["message"] = ["gone"]
    members["deleted.json"] = json.dumps(ledger).encode()
    modified = _write_zip(tmp_path / "with-deletion.zip", members)
    (tmp_path / "again").mkdir()
    restored = _convert(modified, "cuplivo", legacy=True, tmp_path=tmp_path / "again")
    assert json.loads(_members(restored.path)["deleted.json"]) == ledger


def test_jsonl_tool_and_signature_survive(tmp_path):
    source = make_backup(tmp_path / "jsonl.zip", app="cuplivo", kind="jsonl",
                         version=2)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        tool = con.execute(
            "SELECT payload FROM message_part_rows WHERE revision_id=? "
            "AND kind='tool_call'", (KMSG_A2,)).fetchone()
        assert tool is not None and "tool-result" in tool[0]
        artifact = con.execute(
            "SELECT payload FROM provider_artifact_rows WHERE revision_id=? "
            "AND kind='gemini_thought_signature'", (KMSG_A2,)).fetchone()
        assert artifact is not None and artifact[0] == "fixture-signature"
    finally:
        con.close()


def test_forward_compatible_archive_is_projected(tmp_path):
    future_schema = max(DRIFT_VERSIONS) + 1
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    members = _members(source)
    manifest = json.loads(members.pop("manifest.json"))
    db_path = tmp_path / "future.db"
    db_path.write_bytes(members["database/kelivo.db"])
    con = sqlite3.connect(db_path)
    con.execute("CREATE TABLE future_extension (id TEXT)")
    con.execute("INSERT INTO future_extension VALUES ('x')")
    con.execute(f"PRAGMA user_version = {future_schema}")
    con.commit()
    con.close()
    members["database/kelivo.db"] = db_path.read_bytes()
    manifest["database"]["schemaVersion"] = future_schema
    manifest["database"]["minimumReadableSchemaVersion"] = 2
    manifest["entries"]["database/kelivo.db"] = {
        "bytes": len(members["database/kelivo.db"]),
        "sha256": hashlib.sha256(
            members["database/kelivo.db"]).hexdigest(),
    }
    members["manifest.json"] = json.dumps(manifest).encode()
    future = _write_zip(tmp_path / "future.zip", members)
    result = _convert(future, "kelivo", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["schema_version"] == KELIVO_DRIFT
    assert view["conversations"] == 2
    assert "forward_extensions_dropped" in result.codes
    assert "forward_rows_dropped" in result.codes


def test_future_archive_without_declaration_is_rejected(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    members = _members(source)
    manifest = json.loads(members.pop("manifest.json"))
    manifest["formatVersion"] = 9
    manifest.pop("minimumReadableFormatVersion", None)
    members["manifest.json"] = json.dumps(manifest).encode()
    future = _write_zip(tmp_path / "future.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(future)
    assert caught.value.code == "format.unsupported_version"


# ---------------------------------------------------------------------------
# Cross-family projection
# ---------------------------------------------------------------------------

def test_rh_to_kelivo_preserves_parts_selection_and_memory(tmp_path):
    source = make_backup(tmp_path / "rh31.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["selected_text"] == ANSWER_V2
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        row = con.execute(
            "SELECT version_selections_json FROM conversation_rows WHERE id=?",
            (CONV1,)).fetchone()
        assert row is not None
        selections = json.loads(row[0])
        selected_version = selections[NODE1]
        parts = con.execute(
            "SELECT kind, payload FROM message_part_rows WHERE revision_id IN "
            "(SELECT id FROM message_rows WHERE conversation_id=? AND "
            "group_id=? AND version=?) ORDER BY ordinal",
            (CONV1, NODE1, selected_version)).fetchall()
        assert [kind for kind, _ in parts] == [
            "reasoning", "text", "tool_call", "image"]
        assert parts[1][1] == ANSWER_V2
        tool = json.loads(parts[2][1])
        assert tool["content"] == "tool-result"
        image = json.loads(parts[3][1])
        assert image["uri"].startswith("kelivo-file:///upload/")
        memory = con.execute(
            "SELECT type, status, content FROM memory_entry_rows "
            "ORDER BY sort_order").fetchall()
        # The fixture assistant uses global memory, so its private files are
        # dormant and must stay archived; the shared file becomes an active
        # assistant-scoped copy instead of a target-global entry.
        assert ("identity", "archived", "profile text") in memory
        assert ("instruction", "archived", "project body") in memory
        assert ("instruction", "active", "shared") in memory
        workspaces = con.execute(
            "SELECT payload FROM extension_entity_rows WHERE kind='workspace'"
        ).fetchall()
        assert len(workspaces) == 1
        payload = json.loads(workspaces[0][0])
        assert payload.get("hostPath") is None
        assert payload["kind"] == "managed"
    finally:
        con.close()
    assert "workspace_metadata_only" in result.codes


def test_kelivo_to_rh_memory_permissions_and_selection(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["selected_text"] == ANSWER_V2
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        profile = con.execute(
            "SELECT content FROM memory_file WHERE path='/profile.md'"
        ).fetchall()
        preferences = con.execute(
            "SELECT content FROM memory_file WHERE path='/preferences.md'"
        ).fetchall()
        assert profile and "## Identity" in profile[0][0]
        assert "global identity" in profile[0][0]
        assert preferences and "assistant instruction" in preferences[0][0]
        conversation_id = con.execute(
            "SELECT id FROM ConversationEntity WHERE title=?",
            ("Conversation one",)).fetchone()[0]
        node = con.execute(
            "SELECT messages, select_index FROM message_node WHERE "
            "conversation_id=? ORDER BY node_index",
            (conversation_id,)).fetchall()
        revision_node = next(
            item for item in node if len(json.loads(item[0])) > 1)
        selected = json.loads(revision_node[0])[revision_node[1]]
        texts = [part["text"] for part in selected["parts"]
                 if part["type"] == "text"]
        assert ANSWER_V2 in texts
        assert selected["id"] == selected["id"].lower()
        tool_parts = [part for part in selected["parts"]
                      if part["type"] == "tool"]
        assert tool_parts and tool_parts[0]["output"][0]["text"] == "tool-result"
    finally:
        con.close()


def test_kelivo_to_rh_message_ids_are_uuids(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        for row in con.execute("SELECT messages FROM message_node"):
            for message in json.loads(row[0]):
                uuid.UUID(message["id"])
                assert message["id"] == message["id"].lower()
        conversation = con.execute(
            "SELECT id, assistant_id FROM ConversationEntity").fetchall()
        assert all(uuid.UUID(row[0]) for row in conversation)
        assert all(uuid.UUID(row[1]) for row in conversation)
    finally:
        con.close()


def test_group_chat_is_linearized_with_speaker_reference(tmp_path):
    source = make_backup(tmp_path / "group.zip", app="cuplivo",
                         kind="json", version=2, variant="group")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        selected_texts = []
        for row in con.execute("SELECT messages, select_index FROM message_node"):
            messages = json.loads(row[0])
            selected_texts.append("".join(
                part.get("text", "") for part in messages[row[1]]["parts"]
                if part.get("type") == "text"))
    finally:
        con.close()
    assert any(text.startswith("> **") and "answer-v2" in text
               for text in selected_texts)
    assert "unsupported_data" in result.codes
    assert "group chat" in result.categories


def test_workspace_files_are_not_installed_into_rh(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
    assert not any(name.startswith("workspaces/") for name in names)
    assert any(name.startswith("skills/") for name in names)
    assert "workspace_metadata_only" in result.codes


def test_media_and_translation_drop_are_reported(tmp_path):
    source = make_backup(tmp_path / "rh31.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
    assert not any(name.startswith("media_creation/") for name in names)
    assert {"media creation", "translation_history",
            "usage"} <= result.categories


# ---------------------------------------------------------------------------
# Settings and authentication
# ---------------------------------------------------------------------------

def _rh_settings_source(tmp_path: Path, providers: list[dict],
                        assistants: list[dict]) -> Path:
    base = make_backup(tmp_path / "base-rh.zip", app="rikkahub", kind="rh",
                       version=ROOM_LATEST)
    members = _members(base)
    members["settings.json"] = json.dumps({
        "displaySetting": {}, "providers": providers,
        "assistants": assistants, "mcpServers": [], "quickMessages": [],
        "modeInjections": [], "lorebooks": [], "searchServices": [],
        "ttsProviders": [], "asrProviders": [], "assistantTags": [],
    }).encode()
    return _write_zip(tmp_path / "settings-source.zip", members)


def test_chatgpt_account_maps_between_native_types(tmp_path):
    provider = {
        "id": PROVIDER, "type": "chatgpt", "enabled": True,
        "name": "ChatGPT", "customHeaders": [],
        "models": [{"id": MODEL, "modelId": "gpt-5", "displayName": "GPT",
                    "type": "CHAT", "inputModalities": ["TEXT"],
                    "outputModalities": ["TEXT"], "abilities": []}],
        "credential": {
            "accessToken": "access-fixture", "refreshToken": "refresh-fixture",
            "expiresAt": 1_800_000_000_000, "accountId": "acct",
            "email": "user@example.com", "plan": "plus",
        },
    }
    source = _rh_settings_source(tmp_path, [provider], [{
        "id": ASSISTANT, "name": "A", "chatModelId": MODEL,
        "enableMemory": False, "localTools": [], "customHeaders": [],
        "customBodies": [], "presetMessages": [],
    }])
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        row = con.execute(
            "SELECT payload FROM provider_rows WHERE provider_key=?",
            (PROVIDER,)).fetchone()
        payload = json.loads(row[0])
        assert payload["oauthProvider"] == "chatgpt"
        assert payload["useResponseApi"] is True
        assert payload["baseUrl"] == "https://chatgpt.com/backend-api/codex"
        credentials = payload["oauthCredentials"]
        assert credentials["refreshToken"] == "refresh-fixture"
        assert credentials["requiresLogin"] is False
        assert credentials["sessionId"]
        assert "T" in credentials["expiresAt"] or "Z" in credentials["expiresAt"]
    finally:
        con.close()
    # Round-trip back to RikkaHub keeps the native account shape.
    back = _convert(result.path, "rikkahub", tmp_path=tmp_path)
    settings_payload = _settings_of(back.path)
    provider_out = settings_payload["providers"][0]
    assert provider_out["type"] == "chatgpt"
    credential = provider_out["credential"]
    assert credential["refreshToken"] == "refresh-fixture"
    assert credential["expiresAt"] == 1_800_000_000_000
    assert credential["accountId"] == "acct"


def test_grok_signed_out_provider_keeps_models(tmp_path):
    provider = {
        "id": PROVIDER, "type": "grok", "enabled": True, "name": "Grok",
        "customHeaders": [], "credential": None,
        "models": [{"id": MODEL, "modelId": "grok-4", "displayName": "Grok",
                    "type": "CHAT", "inputModalities": ["TEXT"],
                    "outputModalities": ["TEXT"], "abilities": []}],
    }
    source = _rh_settings_source(tmp_path, [provider], [{
        "id": ASSISTANT, "name": "A", "chatModelId": MODEL,
        "enableMemory": False, "localTools": [], "customHeaders": [],
        "customBodies": [], "presetMessages": [],
    }])
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        payload = json.loads(con.execute(
            "SELECT payload FROM provider_rows").fetchone()[0])
        assert payload["oauthProvider"] == "grok"
        assert "oauthCredentials" not in payload
        assert payload["models"] == ["grok-4"]
        assistant = json.loads(con.execute(
            "SELECT payload FROM assistant_rows").fetchone()[0])
        assert assistant["chatModelProvider"] == PROVIDER
    finally:
        con.close()


def test_requires_login_is_not_activated_in_rh(tmp_path):
    settings_payload = {
        "theme_v1": "dark",
        "provider_configs_v1": json.dumps({KPROVIDER: {
            "id": KPROVIDER, "enabled": True, "name": "ChatGPT",
            "apiKey": "", "oauthProvider": "chatgpt",
            "oauthCredentials": {
                "accessToken": "a", "refreshToken": "r",
                "expiresAt": "2030-01-01T00:00:00Z",
                "sessionId": "s", "requiresLogin": True,
            },
            "baseUrl": "https://chatgpt.com/backend-api/codex",
            "providerType": "openai", "useResponseApi": True,
            "models": ["gpt-5"], "modelOverrides": {},
            "customHeaders": [], "customBody": [],
        }}),
        "providers_order_v1": [KPROVIDER],
        "assistants_v1": json.dumps([{
            "id": KASSISTANT, "name": "A",
            "chatModelProvider": KPROVIDER, "chatModelId": "gpt-5",
            "enableMemory": False,
        }]),
    }
    source = _write_zip(tmp_path / "login.zip", {
        "settings.json": json.dumps(settings_payload).encode(),
    })
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    settings_out = _settings_of(result.path)
    provider = settings_out["providers"][0]
    assert provider["type"] == "chatgpt"
    assert provider["credential"] is None
    assert settings_out["assistants"][0]["chatModelId"] is not None


def test_legacy_rh_has_no_account_providers(tmp_path):
    provider = {
        "id": PROVIDER, "type": "chatgpt", "enabled": True,
        "name": "ChatGPT", "customHeaders": [],
        "models": [{"id": MODEL, "modelId": "gpt-5", "displayName": "GPT",
                    "type": "CHAT", "inputModalities": ["TEXT"],
                    "outputModalities": ["TEXT"], "abilities": []}],
        "credential": {
            "accessToken": "a", "refreshToken": "r",
            "expiresAt": 1_800_000_000_000, "accountId": None,
            "email": None, "plan": None,
        },
    }
    source = _rh_settings_source(tmp_path, [provider], [{
        "id": ASSISTANT, "name": "A", "chatModelId": MODEL,
        "enableMemory": False, "localTools": [], "customHeaders": [],
        "customBodies": [], "presetMessages": [],
    }])
    result = _convert(source, "rikkahub", legacy=True, tmp_path=tmp_path)
    settings_payload = _settings_of(result.path)
    assert settings_payload["providers"] == []
    assistants = settings_payload["assistants"]
    assert assistants[0]["chatModelId"] is None
    assert "unsupported_data" in result.codes
    assert "provider" in result.categories


def test_kelivo_feature_keys_and_presets(tmp_path):
    source = make_backup(tmp_path / "rh31.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    settings_json = _settings_of(result.path)
    assistants = json.loads(settings_json["assistants_v1"])
    assert isinstance(assistants[0]["presetMessages"], list)
    assert assistants[0]["presetMessages"][0]["content"] == "preset hello"
    assert assistants[0]["chatModelProvider"] == PROVIDER
    assert assistants[0]["chatModelId"] == "gpt-x"
    assert settings_json["title_model_v1"] == f"{PROVIDER}::gpt-x"
    assert settings_json["translate_prompt_v1"].startswith("Translate for")
    assert "{{" not in settings_json["translate_prompt_v1"]
    assert settings_json["per_chat_model_enabled_v1"] is True


def test_strict_conversion_refuses_lossy_output_without_publishing(tmp_path):
    source = make_backup(tmp_path / "rh31.zip", app="rikkahub", kind="rh",
                         version=31)
    target = tmp_path / "strict-output.zip"
    options = libchatbackups.WriteOptions(format="kelivo", strict=True)
    with pytest.raises(Error) as caught:
        libchatbackups.convert(source, options, output=target)
    assert caught.value.code == "convert.lossy"
    assert any(item["severity"] == "loss"
               for item in caught.value.diagnostics)
    assert not target.exists()
    # The same conversion previews its losses and publishes without loss blocking.
    result = _convert(source, "kelivo", strict=False, tmp_path=tmp_path)
    assert result.losses
    assert result.path.exists()


# ---------------------------------------------------------------------------
# Settings-only and manifest consistency
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("app,kind,version,schema", [
    ("rikkahub", "rh", 31, None),
    ("kelivo", "native", 3, 3),
])
def test_settings_only_never_creates_database(tmp_path, app, kind, version,
                                               schema):
    source = make_backup(tmp_path / "settings.zip", app=app, kind=kind,
                         version=version, schema_version=schema,
                         settings_only=True)
    for target_app in ("rikkahub", "kelivo", "cuplivo"):
        for legacy in (False, True):
            result = _convert(source, target_app, legacy=legacy,
                              tmp_path=tmp_path)
            view = read_observables(result.path)
            assert (view["conversations"], view["messages"]) == (0, 0)
            with zipfile.ZipFile(result.path) as zf:
                names = zf.namelist()
                if "manifest.json" in names:
                    manifest = json.loads(zf.read("manifest.json"))
                    assert manifest["payloadKind"] == "settings-only"
                    assert "database" not in manifest
                if target_app != "rikkahub":
                    assert "database/kelivo.db" not in names
                # A Room source has no standalone database records, and
                # Kelivo-family targets store every kept domain in settings.
                # Room targets may need a database for foreign non-chat
                # records such as workspaces, but never for chats.
                if app == "rikkahub" or target_app != "rikkahub":
                    assert "rikka_hub.db" not in names
                    assert view["database_present"] is False


def test_native_manifest_business_ids_match_settings(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        manifest = json.loads(zf.read("manifest.json"))
        settings_payload = json.loads(zf.read("settings.json"))
    assistants = json.loads(settings_payload["assistants_v1"])
    assert manifest["businessEntityRowIds"]["assistants_v1"] == [
        assistant["id"] for assistant in assistants]
    memory = json.loads(settings_payload["memory_entries_v1"])
    assert manifest["businessEntityRowIds"]["memory_entries_v1"] == [
        entry["id"] for entry in memory]
    entries = manifest["entries"]
    assert "manifest.json" not in entries
    assert "settings.json" in entries
    assert manifest["includeFiles"] is True
    assert all(root in {"settings.json", "upload", "images", "avatars",
                        "fonts", "sessions", "skills", "workspaces",
                        "database"}
               for name in entries for root in [name.split("/", 1)[0]])


def test_kelivo_to_cuplivo_native_preserves_tables_and_files(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "cuplivo", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["manifest_ok"] is True
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
        db = tmp_path / "native-out.db"
        db.write_bytes(zf.read("database/kelivo.db"))
        settings_payload = json.loads(zf.read("settings.json"))
    assert "skills/fixture-skill/SKILL.md" in names
    assert "workspaces/workspace-1/files/notes.txt" in names
    con = sqlite3.connect(db)
    try:
        assert con.execute(
            "SELECT COUNT(*) FROM memory_entry_rows").fetchone()[0] >= 1
        assert con.execute(
            "SELECT COUNT(*) FROM extension_entity_rows").fetchone()[0] >= 2
        conversation = con.execute(
            "SELECT extras_json FROM conversation_rows WHERE id='conv-1'"
        ).fetchone()[0]
        assert "workspace.id" in conversation
        assert "per_chat_model_enabled_v1" in settings_payload
    finally:
        con.close()


def test_cuplivo_proactive_and_manual_compress_are_pruned(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="cuplivo",
                         kind="native", version=3, schema_version=3)
    members = _members(source)
    settings_payload = json.loads(members["settings.json"])
    settings_payload["manual_compress_quality_v1"] = 80
    settings_payload["proactive_care_decision_model_v1"] = "model"
    assistants = json.loads(settings_payload["assistants_v1"])
    assistants[0]["enableProactiveCare"] = True
    assistants[0]["proactiveCarePrompt"] = "check in"
    settings_payload["assistants_v1"] = json.dumps(assistants)
    members["settings.json"] = json.dumps(settings_payload).encode()
    manifest = json.loads(members["manifest.json"])
    manifest["entries"]["settings.json"] = {
        "bytes": len(members["settings.json"]),
        "sha256": hashlib.sha256(members["settings.json"]).hexdigest(),
    }
    members["manifest.json"] = json.dumps(manifest).encode()
    source = _write_zip(tmp_path / "cuplivo-prune.zip", members)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        output_settings = json.loads(zf.read("settings.json"))
        db = tmp_path / "pruned.db"
        db.write_bytes(zf.read("database/kelivo.db"))
    assert "manual_compress_quality_v1" not in output_settings
    assert "proactive_care_decision_model_v1" not in output_settings
    output_assistants = json.loads(output_settings["assistants_v1"])
    assert "enableProactiveCare" not in output_assistants[0]
    con = sqlite3.connect(db)
    try:
        keys = {row[0] for row in con.execute(
            "SELECT key FROM preference_rows")}
        assert "manual_compress_quality_v1" not in keys
        payload = json.loads(con.execute(
            "SELECT payload FROM assistant_rows").fetchone()[0])
        assert "enableProactiveCare" not in payload
    finally:
        con.close()
    assert "cuplivo semantics" in result.categories


def test_malformed_rh_message_json_is_rejected(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    members = _members(source)
    db_path = tmp_path / "bad.db"
    db_path.write_bytes(members["rikka_hub.db"])
    con = sqlite3.connect(db_path)
    con.execute("UPDATE message_node SET messages='not-json'")
    con.commit()
    con.close()
    members["rikka_hub.db"] = db_path.read_bytes()
    broken = _write_zip(tmp_path / "bad-message.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(broken)
    assert caught.value.code == "input.invalid"


def test_room_identity_mismatch_is_rejected(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    members = _members(source)
    db_path = tmp_path / "bad-identity.db"
    db_path.write_bytes(members["rikka_hub.db"])
    con = sqlite3.connect(db_path)
    con.execute("UPDATE room_master_table SET identity_hash='deadbeef'")
    con.commit()
    con.close()
    members["rikka_hub.db"] = db_path.read_bytes()
    broken = _write_zip(tmp_path / "bad-identity.zip", members)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(broken)
    assert caught.value.code == "input.invalid"
    assert "identity" in caught.value.message


def test_group_lineages_are_split_for_kelivo_native_target(tmp_path):
    source = make_backup(tmp_path / "group.zip", app="cuplivo",
                         kind="json", version=2, variant="group")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        rows = con.execute(
            "SELECT id, group_id, version, sender_id FROM message_rows "
            "WHERE conversation_id='conv-1' ORDER BY message_order"
        ).fetchall()
        by_id = {row[0]: row for row in rows}
        assert by_id["k-a2"][1] != by_id["k-a0"][1]
        assert by_id["k-a2"][1] != by_id["k-a5"][1]
        assert by_id["k-a2"][3] == KASSISTANT
        selections = json.loads(con.execute(
            "SELECT version_selections_json FROM conversation_rows "
            "WHERE id='conv-1'").fetchone()[0])
        assert selections == {by_id["k-a2"][1]: 2}
    finally:
        con.close()
    assert "group lineage" in result.categories


def test_native_receipts_and_no_streaming_sidecars(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "cuplivo", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
        db = tmp_path / "receipts.db"
        db.write_bytes(zf.read("database/kelivo.db"))
    assert not any(name.endswith(("-wal", "-shm", "-journal"))
                   for name in names)
    con = sqlite3.connect(db)
    try:
        rows = con.execute(
            "SELECT key, value FROM chat_storage_meta_rows "
            "WHERE key IN ('hive_migration_complete_v1',"
            " 'business_migration_complete_v1', 'active_streaming_ids')"
        ).fetchall()
        assert ("hive_migration_complete_v1", "true") in rows
        assert ("business_migration_complete_v1", "true") in rows
        assert all(key != "active_streaming_ids" for key, _ in rows)
        assert con.execute(
            "SELECT COUNT(*) FROM message_rows WHERE is_streaming != 0"
        ).fetchone()[0] == 0
    finally:
        con.close()
