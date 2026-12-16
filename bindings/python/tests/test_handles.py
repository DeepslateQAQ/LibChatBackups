import libchatbackups
import pytest


def test_closed_document_rejects_methods(chatgpt_parts) -> None:
    document = libchatbackups.parse(chatgpt_parts)
    document.close()
    with pytest.raises(libchatbackups.LibChatBackupsError) as caught:
        document.list("conversation")
    assert caught.value.code == "handle.closed"
    assert caught.value.diagnostics == []


def test_document_context_manager(chatgpt_parts) -> None:
    with libchatbackups.parse(chatgpt_parts) as document:
        assert document.format == "chatgpt"
    with pytest.raises(libchatbackups.LibChatBackupsError) as caught:
        document.format
    assert caught.value.code == "handle.closed"


def test_plan_context_manager(chatgpt_parts) -> None:
    document = libchatbackups.parse(chatgpt_parts)
    options = libchatbackups.WriteOptions("kelivo", strict=False)
    with libchatbackups.prepare(document, options) as plan:
        assert plan.format == "kelivo"
    with pytest.raises(libchatbackups.LibChatBackupsError) as caught:
        plan.counts
    assert caught.value.code == "handle.closed"
