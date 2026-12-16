"""Core conversion behavior: parts, tools, attachments, boundaries, settings."""

from __future__ import annotations

import json
import sqlite3
import zipfile
from dataclasses import dataclass
from pathlib import Path

import libchatbackups
import pytest

from backup_fixtures import (
    ANSWER_V2,
    KASSISTANT,
    KGROUP1,
    KMSG_A2,
    MODEL,
    PROVIDER,
    make_backup,
    read_observables,
)

Error = libchatbackups.LibChatBackupsError

# RikkaHub's device-local file URL prefix, stored verbatim in Room parts.
RH_FILE_PREFIX = "file:///data/user/0/me.rerere.rikkahub/files/"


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


def _convert(source: Path, fmt: str, *, legacy: bool = False,
             strict: bool = False, tmp_path: Path) -> Converted:
    document = libchatbackups.parse(source)
    try:
        options = libchatbackups.WriteOptions(
            format=fmt, legacy=legacy, strict=strict)
        plan = libchatbackups.prepare(document, options)
        try:
            out = Path(tmp_path) / f"o-{fmt}-{int(legacy)}.zip"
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


def _payload_db(zip_path: Path, tmp_path: Path) -> Path:
    """Unpack the produced database so plain sqlite3 can inspect it."""
    with zipfile.ZipFile(zip_path) as zf:
        for name in ("rikka_hub.db", "database/kelivo.db"):
            if name in zf.namelist():
                db = Path(tmp_path) / f"stage-{zip_path.stem}-{name.split('/')[-1]}"
                db.write_bytes(zf.read(name))
                return db
    raise AssertionError(f"no database in {zip_path.name}")


def _settings_of(zip_path: Path) -> dict:
    with zipfile.ZipFile(zip_path) as zf:
        return json.loads(zf.read("settings.json"))


def _settings_only_json(tmp_path: Path, settings_payload: dict) -> Path:
    path = tmp_path / "settings.zip"
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("settings.json", json.dumps(settings_payload))
    return path


def _kelivo_provider(provider_id: str) -> dict:
    return {
        "id": provider_id, "enabled": True, "name": provider_id,
        "apiKey": "k", "baseUrl": f"https://{provider_id}.example/v1",
        "providerType": "openai", "models": ["shared"],
        "modelOverrides": {"shared": {"name": "Shared"}},
        "customHeaders": [], "customBody": [],
    }


# ---------------------------------------------------------------------------
# Legacy markers
# ---------------------------------------------------------------------------

def _json1_document(content: str) -> dict:
    return {
        "version": 1,
        "conversations": [{
            "id": "c1", "title": "T",
            "createdAt": "2026-01-01T00:00:00.000",
            "updatedAt": "2026-01-01T00:00:01.000",
            "messageIds": ["m1"], "isPinned": False, "mcpServerIds": [],
            "assistantId": None, "truncateIndex": -1,
            "versionSelections": {}, "summary": None,
            "lastSummarizedMessageCount": 0, "chatSuggestions": [],
            "conversationKind": "normal",
        }],
        "messages": [{
            "id": "m1", "role": "assistant", "content": content,
            "timestamp": "2026-01-01T00:00:00.000", "modelId": None,
            "providerId": None, "totalTokens": None, "conversationId": "c1",
            "isStreaming": False, "reasoningText": None,
            "reasoningStartAt": None, "reasoningFinishedAt": None,
            "translation": None, "reasoningSegmentsJson": None,
            "groupId": "m1", "subgroupId": None, "version": 0,
            "promptTokens": None, "completionTokens": None,
            "cachedTokens": None, "durationMs": None, "isPreset": False,
            "speakerAssistantId": None,
        }],
        "toolEvents": {}, "geminiThoughtSigs": {},
        "groupChats": [], "groupMembers": [],
    }


def test_legacy_marker_parser_skips_code(tmp_path):
    content = ("before\n```\n[image:code.png]\n```\n"
               "inline `[file:a|b|c]`\n[image:real.png]\n"
               "[file:x.txt|n.txt|text/plain]")
    source = _write_zip(tmp_path / "markers.zip", {
        "settings.json": json.dumps({"theme_v1": "dark"}).encode(),
        "chats.json": json.dumps(_json1_document(content)).encode(),
    })
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        rows = con.execute(
            "SELECT kind, payload FROM message_part_rows "
            "WHERE conversation_id='c1' ORDER BY ordinal").fetchall()
    finally:
        con.close()
    assert [kind for kind, _ in rows] == ["text", "image", "file"]
    text = rows[0][1]
    assert "[image:code.png]" in text
    assert "`[file:a|b|c]`" in text
    image = json.loads(rows[1][1])
    assert image["uri"] == "real.png"
    attachment = json.loads(rows[2][1])
    assert attachment["name"] == "n.txt"


def test_legacy_plain_content_promotes_markers(tmp_path):
    source = make_backup(tmp_path / "json1.zip", app="kelivo", kind="json",
                         version=1)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        row = con.execute(
            "SELECT payload FROM message_part_rows WHERE revision_id IN "
            "(SELECT id FROM message_rows WHERE conversation_id='conv-2' "
            "AND role='assistant') AND kind='image'").fetchone()
        assert row is not None
        assert json.loads(row[0])["uri"].startswith("kelivo-file:///upload/")
        text = con.execute(
            "SELECT payload FROM message_part_rows WHERE revision_id IN "
            "(SELECT id FROM message_rows WHERE conversation_id='conv-2' "
            "AND role='assistant') AND kind='text'").fetchone()[0]
        assert "[image:" not in text
    finally:
        con.close()


# ---------------------------------------------------------------------------
# Parts, tools, usage
# ---------------------------------------------------------------------------

def test_parts_order_and_tool_round_trip(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    rh = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(rh.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        conversation_id = con.execute(
            "SELECT id FROM ConversationEntity WHERE title='Conversation one'"
        ).fetchone()[0]
        rows = con.execute(
            "SELECT messages, select_index FROM message_node WHERE "
            "conversation_id=? ORDER BY node_index",
            (conversation_id,)).fetchall()
        selected = json.loads(rows[1][0])[rows[1][1]]
        kinds = [part["type"] for part in selected["parts"]]
        assert kinds == ["reasoning", "text", "tool"]
        assert selected["usage"]["promptTokens"] == 3
        assert selected["lastUsage"]["completionTokens"] == 2
    finally:
        con.close()
    back = _convert(rh.path, "kelivo", tmp_path=tmp_path)
    db = _payload_db(back.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        conversation_id = con.execute(
            "SELECT id FROM conversation_rows WHERE title='Conversation one'"
        ).fetchone()[0]
        rows = con.execute(
            "SELECT id, version, prompt_tokens, completion_tokens, "
            "cached_tokens, total_tokens, extras_json FROM message_rows "
            "WHERE conversation_id=? ORDER BY message_order",
            (conversation_id,)).fetchall()
        assistant = next(row for row in rows if row[2] == 3)
        assert assistant[2:6] == (3, 4, 1, 7)
        extras = json.loads(assistant[6])
        assert extras["tokens.finish"]["promptTokens"] == 1
        event = con.execute(
            "SELECT payload FROM message_part_rows WHERE revision_id=? "
            "AND kind='tool_call'", (assistant[0],)).fetchone()
        assert json.loads(event[0])["content"] == "tool-result"
    finally:
        con.close()


def test_attachments_map_and_missing_file_is_marked(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31, variant="missing-file")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    assert "source_file_missing" in result.codes
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        payloads = [json.loads(row[0]) for row in con.execute(
            "SELECT payload FROM message_part_rows WHERE kind='image'")]
        assert any(payload["uri"] == "kelivo-file:///upload/fixture.png"
                   for payload in payloads)
        assert any(payload.get("unavailable") for payload in payloads)
    finally:
        con.close()


def test_attachment_references_use_rh_upload_mapping(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        message_rows = con.execute(
            "SELECT messages FROM message_node WHERE conversation_id="
            "(SELECT id FROM ConversationEntity WHERE title='Conversation two')"
        ).fetchall()
        parts = [part for row in message_rows
                 for message in json.loads(row[0])
                 for part in message["parts"]]
        document = next(part for part in parts
                        if part["type"] == "document")
        assert document["url"].startswith(RH_FILE_PREFIX + "upload/")
        managed = con.execute(
            "SELECT relative_path FROM managed_files").fetchall()
        assert any(RH_FILE_PREFIX + row[0] == document["url"]
                   for row in managed)
    finally:
        con.close()


def test_unknown_part_kind_is_reported(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="unknown-part")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    assert result.path.exists()
    assert "unsupported_data" in result.codes
    assert "message part" in result.categories


# ---------------------------------------------------------------------------
# Context boundary
# ---------------------------------------------------------------------------

def test_rh_checkpoint_becomes_kelivo_truncate_index(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31, variant="checkpoint")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute(
            "SELECT truncate_index FROM conversation_rows LIMIT 1"
        ).fetchone()[0] == 1
    finally:
        con.close()
    assert "context_boundary_approximated" in result.codes


def test_kelivo_truncate_index_becomes_rh_checkpoint(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="truncate")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        conversation_id = con.execute(
            "SELECT id FROM ConversationEntity WHERE title='Conversation one'"
        ).fetchone()[0]
        rows = con.execute(
            "SELECT messages, select_index FROM message_node WHERE "
            "conversation_id=? ORDER BY node_index",
            (conversation_id,)).fetchall()
        selected = json.loads(rows[1][0])[rows[1][1]]
        assert selected.get("isContextCheckpoint") is True
    finally:
        con.close()
    assert "context_boundary_approximated" in result.codes


def test_empty_context_is_not_faked_as_empty_message(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="truncate-empty")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    view = read_observables(result.path)
    assert view["selected_text"] == ANSWER_V2
    assert (view["conversations"], view["messages"]) == (2, 6)
    assert "context_boundary_approximated" in result.codes


def test_legacy_rh_reports_context_boundary_loss(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="truncate")
    result = _convert(source, "rikkahub", legacy=True, tmp_path=tmp_path)
    assert "unsupported_data" in result.codes
    assert any(item["severity"] == "loss"
               and item["category"] == "context boundary"
               for item in result.diagnostics)


# ---------------------------------------------------------------------------
# Memory edge cases
# ---------------------------------------------------------------------------

def test_blank_and_archived_memory_are_dropped(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="memory-edge")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        contents = " ".join(row[0] for row in con.execute(
            "SELECT content FROM memory_file"))
        assert "archived entry" not in contents
        assert "xxxx" in contents  # large content is kept, only warned about
    finally:
        con.close()
    assert "memory_blank_content_unsupported" in result.codes
    assert "unsupported_data" in result.codes
    assert "48KiB" in result.details


def test_blank_rh_memory_file_is_dropped_for_kelivo(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31, variant="memory-blank")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute(
            "SELECT COUNT(*) FROM memory_entry_rows WHERE content='   \n'"
        ).fetchone()[0] == 0
    finally:
        con.close()
    assert "memory_blank_content_unsupported" in result.codes


# ---------------------------------------------------------------------------
# Selection edge cases
# ---------------------------------------------------------------------------

def _incremental_document(message_ids: list[str]) -> dict:
    messages = []
    for message_id, version, text in (("u1", 0, "q"), ("a0", 0, "v0"),
                                      ("a5", 5, "v5")):
        messages.append({
            "id": message_id, "role": "user" if message_id == "u1"
            else "assistant", "content": text,
            "timestamp": "2026-01-01T00:00:00.000", "modelId": None,
            "providerId": None, "totalTokens": None, "conversationId": "c1",
            "isStreaming": False, "reasoningText": None,
            "reasoningStartAt": None, "reasoningFinishedAt": None,
            "translation": None, "reasoningSegmentsJson": None,
            "groupId": "u1" if message_id == "u1" else "g1",
            "subgroupId": None, "version": version,
            "promptTokens": None, "completionTokens": None,
            "cachedTokens": None, "durationMs": None, "isPreset": False,
            "speakerAssistantId": None,
        })
    return {
        "version": 2,
        "conversations": [{
            "id": "c1", "title": "T",
            "createdAt": "2026-01-01T00:00:00.000",
            "updatedAt": "2026-01-01T00:00:01.000",
            "messageIds": message_ids, "isPinned": False,
            "mcpServerIds": [], "assistantId": None, "truncateIndex": -1,
            "versionSelections": {"g1": 2}, "summary": None,
            "lastSummarizedMessageCount": 0, "chatSuggestions": [],
            "conversationKind": "normal",
        }],
        "messages": messages, "toolEvents": {}, "geminiThoughtSigs": {},
        "groupChats": [], "groupMembers": [],
    }


def _incremental_source(tmp_path: Path, message_ids: list[str]) -> Path:
    return _write_zip(tmp_path / "incremental.zip", {
        "settings.json": json.dumps({"theme_v1": "dark"}).encode(),
        "chats.json": json.dumps(
            _incremental_document(message_ids)).encode(),
    })


@pytest.mark.parametrize("message_ids", [["u1", "a0", "a5"], ["u1", "a0"]])
def test_complete_history_with_missing_selection_is_rejected(tmp_path, message_ids):
    # A JSON2 list of representatives is valid even with fewer IDs than rows.
    source = _incremental_source(tmp_path, message_ids)
    with pytest.raises(Error) as caught:
        libchatbackups.parse(source)
    assert caught.value.code == "input.conflict"


def test_incomplete_source_selection_falls_back_and_reports(tmp_path):
    source = _incremental_source(tmp_path, ["u1", "a0", "a2", "a5"])
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    assert "selection_unavailable" in result.codes
    assert "source_completeness_unknown" in result.codes
    con = sqlite3.connect(_payload_db(result.path, tmp_path))
    try:
        selections = con.execute(
            "SELECT version_selections_json FROM conversation_rows WHERE id='c1'"
        ).fetchone()[0]
        assert json.loads(selections)["g1"] == 5
    finally:
        con.close()


@pytest.mark.parametrize("target", ["kelivo", "cuplivo"])
def test_two_revision_groups_keep_choices_and_boundary(tmp_path, target):
    doc = _incremental_document(["u1", "a0", "a5", "u2", "b0", "b5"])
    conversation = doc["conversations"][0]
    conversation["versionSelections"] = {"g1": 5, "g2": 0}
    conversation["truncateIndex"] = 3
    question, first, last = doc["messages"]
    # A full ID list restores the order even when physical rows are shuffled.
    doc["messages"] = [
        dict(first, id="b0", groupId="g2"), first, last, question,
        dict(question, id="u2", groupId="u2"), dict(last, id="b5", groupId="g2"),
    ]
    source = _write_zip(tmp_path / "two-groups.zip", {
        "settings.json": b'{"theme_v1":"dark"}',
        "chats.json": json.dumps(doc).encode(),
    })
    result = _convert(source, target, legacy=True, tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        wire = json.loads(zf.read("chats.json"))
    row = wire["conversations"][0]
    assert [m["id"] for m in wire["messages"]] == conversation["messageIds"]
    if target == "kelivo":
        assert row["messageIds"] == conversation["messageIds"]
        assert row["versionSelections"] == {"g1": 1, "g2": 0}
        assert row["truncateIndex"] == 3
    else:
        assert row["messageIds"] == ["u1", "a5", "u2", "b0"]
        assert row["versionSelections"] == {"g1": 5, "g2": 0}
        assert row["truncateIndex"] == 2
        assert row["conversationKind"] == "normal"
    restored = _convert(result.path, "kelivo", tmp_path=tmp_path)
    con = sqlite3.connect(_payload_db(restored.path, tmp_path))
    try:
        cutoff, choices = con.execute(
            "SELECT truncate_index, version_selections_json FROM conversation_rows"
        ).fetchone()
        assert cutoff == 2
        assert json.loads(choices) == {"g1": 5, "g2": 0}
    finally:
        con.close()


def test_group_subgroup_survives_cuplivo_legacy_target(tmp_path):
    source = make_backup(tmp_path / "group.zip", app="cuplivo",
                         kind="json", version=2, variant="group")
    result = _convert(source, "cuplivo", legacy=True, tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        document = json.loads(zf.read("chats.json"))
    assert document["version"] == 2
    assert document["groupChats"]
    assert document["groupMembers"]
    assistant = [message for message in document["messages"]
                 if message["id"] == KMSG_A2][0]
    assert assistant["subgroupId"] == "sub-1"
    assert assistant["speakerAssistantId"] == KASSISTANT
    assert document["conversations"][0]["versionSelections"][KGROUP1] == 2
    assert document["conversations"][0]["messageIds"] == ["k-user-1", "k-a5", KMSG_A2]


def test_group_lineages_survive_kelivo_legacy_target(tmp_path):
    source = make_backup(tmp_path / "group.zip", app="cuplivo",
                         kind="json", version=2, variant="group")
    result = _convert(source, "kelivo", legacy=True, tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        document = json.loads(zf.read("chats.json"))
    by_id = {message["id"]: message for message in document["messages"]}
    answer = by_id[KMSG_A2]
    assert answer["groupId"] != by_id["k-a0"]["groupId"]
    assert answer["content"].startswith("> **")
    assert ANSWER_V2 in answer["content"]
    assert document["conversations"][0]["versionSelections"] == {answer["groupId"]: 0}
    assert "group lineage" in result.categories


# ---------------------------------------------------------------------------
# Settings pairing
# ---------------------------------------------------------------------------

def test_provider_model_pairing_uses_provider_and_logical_id(tmp_path):
    settings_payload = {
        "provider_configs_v1": json.dumps({
            "p1": _kelivo_provider("p1"), "p2": _kelivo_provider("p2")}),
        "providers_order_v1": ["p1", "p2"],
        "assistants_v1": json.dumps([{
            "id": "a", "name": "A", "chatModelProvider": "p2",
            "chatModelId": "shared", "enableMemory": False,
        }]),
    }
    source = _settings_only_json(tmp_path, settings_payload)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    settings_out = _settings_of(result.path)
    providers = settings_out["providers"]
    assert [provider["name"] for provider in providers] == ["p1", "p2"]
    assistant = settings_out["assistants"][0]
    assert assistant["chatModelId"] == providers[1]["models"][0]["id"]
    assert assistant["chatModelId"] != providers[0]["models"][0]["id"]
    assert providers[1]["id"] not in ("p1", "p2")


def test_unqualified_model_name_only_when_unique(tmp_path):
    settings_payload = {
        "provider_configs_v1": json.dumps({
            "p1": _kelivo_provider("p1"), "p2": _kelivo_provider("p2")}),
        "providers_order_v1": ["p1", "p2"],
        "assistants_v1": json.dumps([{
            "id": "a", "name": "A", "chatModelId": "shared",
            "enableMemory": False,
        }]),
    }
    source = _settings_only_json(tmp_path, settings_payload)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    settings_out = _settings_of(result.path)
    assert settings_out["assistants"][0].get("chatModelId") is None
    assert "identity_reference_unresolved" in result.codes


def test_unique_unqualified_model_resolves(tmp_path):
    settings_payload = {
        "provider_configs_v1": json.dumps({"p1": _kelivo_provider("p1")}),
        "providers_order_v1": ["p1"],
        "assistants_v1": json.dumps([{
            "id": "a", "name": "A", "chatModelId": "shared",
            "enableMemory": False,
        }]),
    }
    source = _settings_only_json(tmp_path, settings_payload)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    settings_out = _settings_of(result.path)
    providers = settings_out["providers"]
    assert settings_out["assistants"][0]["chatModelId"] == \
        providers[0]["models"][0]["id"]


# ---------------------------------------------------------------------------
# No hidden carry channels
# ---------------------------------------------------------------------------

def test_output_has_no_sidecar_or_private_fields(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    sidecars = [path.name for path in tmp_path.iterdir()
                if path.is_file() and ".skills." in path.name]
    assert sidecars == []
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        payloads = [row[0] for row in con.execute(
            "SELECT payload FROM message_part_rows")]
        assert payloads
        assert all("x_rikkelivo" not in payload for payload in payloads)
    finally:
        con.close()


# ---------------------------------------------------------------------------
# Authentication and provider kinds
# ---------------------------------------------------------------------------

def _kelivo_settings_only(tmp_path: Path, provider: dict,
                          assistant: dict | None = None) -> Path:
    payload = {
        "provider_configs_v1": json.dumps({"p1": provider}),
        "providers_order_v1": ["p1"],
        "assistants_v1": json.dumps([assistant or {
            "id": "a1", "name": "A", "chatModelProvider": "p1",
            "chatModelId": "m1", "enableMemory": False,
        }]),
    }
    return _settings_only_json(tmp_path, payload)


def test_kimi_and_claude_oauth_are_unsupported(tmp_path):
    for oauth in ("kimi", "claude"):
        provider = {
            "id": "p1", "enabled": True, "name": oauth, "apiKey": "",
            "oauthProvider": oauth, "oauthCredentials": {
                "accessToken": "a", "refreshToken": "r",
                "expiresAt": "2030-01-01T00:00:00Z", "sessionId": "s"},
            "baseUrl": "https://example.com", "providerType": "openai",
            "models": ["m1"], "modelOverrides": {},
            "customHeaders": [], "customBody": [],
        }
        case_dir = tmp_path / oauth
        case_dir.mkdir()
        source = _kelivo_settings_only(case_dir, provider)
        result = _convert(source, "rikkahub", tmp_path=case_dir)
        settings_out = _settings_of(result.path)
        assert settings_out.get("providers", []) == []
        assert settings_out["assistants"][0].get("chatModelId") is None
        assert "unsupported_data" in result.codes


def test_active_multi_key_provider_is_dropped(tmp_path):
    provider = {
        "id": "p1", "enabled": True, "name": "Multi", "apiKey": "",
        "multiKeyEnabled": True,
        "apiKeys": [{"id": "k1", "key": "secret"}],
        "baseUrl": "https://example.com", "providerType": "openai",
        "models": ["m1"], "modelOverrides": {},
        "customHeaders": [], "customBody": [],
    }
    source = _kelivo_settings_only(tmp_path, provider)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    assert _settings_of(result.path).get("providers", []) == []
    assert "unsupported_data" in result.codes


def test_inactive_multi_key_is_kept_with_warning(tmp_path):
    provider = {
        "id": "p1", "enabled": True, "name": "Multi", "apiKey": "primary",
        "multiKeyEnabled": False,
        "apiKeys": [{"id": "k1", "key": "secret"}],
        "baseUrl": "https://example.com", "providerType": "openai",
        "models": ["m1"], "modelOverrides": {},
        "customHeaders": [], "customBody": [],
    }
    source = _kelivo_settings_only(tmp_path, provider)
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    providers = _settings_of(result.path)["providers"]
    assert len(providers) == 1
    assert providers[0]["apiKey"] == "primary"
    assert "unsupported_data" in result.codes
    assert "provider auth" in result.categories


def test_provider_overwrite_model_is_dropped(tmp_path):
    settings_payload = {
        "displaySetting": {},
        "providers": [{
            "id": PROVIDER, "type": "openai", "enabled": True,
            "name": "P", "apiKey": "k", "baseUrl": "https://example.com",
            "chatCompletionsPath": "/chat/completions",
            "useResponseApi": False, "customHeaders": [],
            "models": [{
                "id": MODEL, "modelId": "m1", "displayName": "M",
                "type": "CHAT", "inputModalities": ["TEXT"],
                "outputModalities": ["TEXT"], "abilities": [],
                "providerOverwrite": {
                    "id": "sub", "type": "openai", "enabled": True,
                    "name": "sub", "apiKey": "k", "baseUrl": "https://sub",
                    "models": [],
                },
            }],
        }],
        "assistants": [], "mcpServers": [], "quickMessages": [],
        "modeInjections": [], "lorebooks": [], "searchServices": [],
        "ttsProviders": [], "asrProviders": [], "assistantTags": [],
    }
    source = _settings_only_json(tmp_path, settings_payload)
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    settings_out = _settings_of(result.path)
    providers = json.loads(settings_out["provider_configs_v1"])
    assert providers == {}
    assert "providerOverwrite" in result.details


# ---------------------------------------------------------------------------
# Truncation and legacy memory
# ---------------------------------------------------------------------------

def test_jsonl_truncate_index_is_logical(tmp_path):
    source = make_backup(tmp_path / "jsonl.zip", app="cuplivo",
                         kind="jsonl", version=2, variant="truncate")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        conversation_id = con.execute(
            "SELECT id FROM ConversationEntity WHERE title='Conversation one'"
        ).fetchone()[0]
        rows = con.execute(
            "SELECT messages, select_index FROM message_node WHERE "
            "conversation_id=? ORDER BY node_index",
            (conversation_id,)).fetchall()
        selected = json.loads(rows[1][0])[rows[1][1]]
        assert selected.get("isContextCheckpoint") is True
    finally:
        con.close()


def test_kelivo_entries_become_one_legacy_memory_row_each(tmp_path):
    source = make_backup(tmp_path / "native.zip", app="kelivo",
                         kind="native", version=3, schema_version=3,
                         variant="memory-edge")
    result = _convert(source, "rikkahub", legacy=True, tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        rows = con.execute("SELECT content FROM MemoryEntity").fetchall()
        assert len(rows) == 1
        assert rows[0][0].startswith("xxxx")
    finally:
        con.close()


def test_rh_upload_subdirectories_are_not_installed(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31)
    with zipfile.ZipFile(source) as zf:
        members = {name: zf.read(name) for name in zf.namelist()}
    members["upload/sub/nested.png"] = b"x"
    nested = _write_zip(tmp_path / "nested.zip", members)
    target = tmp_path / "strict-nested.zip"
    options = libchatbackups.WriteOptions(format="rikkahub", strict=True)
    with pytest.raises(Error) as caught:
        libchatbackups.convert(nested, options, output=target)
    assert caught.value.code == "convert.lossy"
    assert not target.exists()
    result = _convert(nested, "rikkahub", tmp_path=tmp_path)
    with zipfile.ZipFile(result.path) as zf:
        names = zf.namelist()
    assert "upload/sub/nested.png" not in names
    assert "upload/fixture.png" in names
    assert "unknown_member" in result.codes


def test_epoch_zero_timestamp_is_not_replaced(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31, variant="epoch-zero")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        timestamps = [row[0] for row in con.execute(
            "SELECT timestamp FROM message_rows")]
        assert 0 in timestamps
    finally:
        con.close()


def test_missing_message_time_falls_back_with_diagnostic(tmp_path):
    source = make_backup(tmp_path / "rh.zip", app="rikkahub", kind="rh",
                         version=31, variant="missing-time")
    result = _convert(source, "kelivo", tmp_path=tmp_path)
    assert any(item["code"] == "value_defaulted"
               and item["category"] == "timestamp"
               for item in result.diagnostics)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        # Conversation one was created at 1000 ms; the missing message time
        # falls back to it (1000 ms -> 1_000_000 us), never to "now".
        assert con.execute(
            "SELECT timestamp FROM message_rows WHERE role='assistant' "
            "AND version != 0 LIMIT 1").fetchone()[0] == 1_000_000
    finally:
        con.close()


def test_usage_backfill_missing_time_falls_back_and_counts(tmp_path):
    source = make_backup(tmp_path / "rh24.zip", app="rikkahub", kind="rh",
                         version=24, variant="missing-time")
    result = _convert(source, "rikkahub", tmp_path=tmp_path)
    assert any(item["code"] == "value_defaulted"
               and item["category"] == "timestamp"
               for item in result.diagnostics)
    db = _payload_db(result.path, tmp_path)
    con = sqlite3.connect(db)
    try:
        assert con.execute(
            "SELECT created_at FROM usage_record").fetchone()[0] == 1000
    finally:
        con.close()
