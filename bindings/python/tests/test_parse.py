import libchatbackups


def test_detect_and_parse_chatgpt_parts(chatgpt_parts) -> None:
    detections = libchatbackups.detect(chatgpt_parts)
    matches = [entry for entry in detections if entry["id"] == "chatgpt" and entry["matched"]]
    assert len(matches) == 1
    assert matches[0]["requires_password"] is False

    document = libchatbackups.parse(chatgpt_parts)
    assert document.format == "chatgpt"
    conversations = document.list("conversation")
    assert conversations
    first = document.get("conversation", conversations[0]["id"])
    assert first["kind"] == "conversation"
    assert isinstance(first["data"], dict)
    assert isinstance(document.diagnostics, list)


def test_explicit_format_disambiguates(chatgpt_parts) -> None:
    document = libchatbackups.parse(
        chatgpt_parts, libchatbackups.ParseOptions(format="chatgpt")
    )
    assert document.format == "chatgpt"
