import libchatbackups


def test_formats_exposes_builtin_ids() -> None:
    entries = libchatbackups.formats()
    assert isinstance(entries, list)
    by_id = {entry["id"]: entry for entry in entries}
    assert {
        "rikkahub",
        "kelivo",
        "cuplivo",
        "cherry-studio",
        "chatgpt",
        "deepseek",
        "xai",
        "claude",
    } <= set(by_id)
    capabilities = by_id["rikkahub"]["capabilities"]
    assert capabilities["read"] is True
    assert capabilities["write"] is True
    assert by_id["chatgpt"]["capabilities"]["read"] is True
    assert by_id["chatgpt"]["capabilities"]["write"] is False
