import libchatbackups
import pytest


def test_write_options_defaults() -> None:
    options = libchatbackups.WriteOptions("kelivo")
    assert options.format == "kelivo"
    assert options.legacy is False
    assert options.strict is True
    assert options.exclude_credentials is False
    assert options.allow_plaintext is False
    assert options.password is None
    assert options.encryption is None


def test_write_options_override() -> None:
    options = libchatbackups.WriteOptions(
        "cuplivo", legacy=True, strict=False, exclude_credentials=True, encryption="v3"
    )
    assert options.legacy is True
    assert options.strict is False
    assert options.exclude_credentials is True
    assert options.encryption == "v3"


def test_parse_options_defaults() -> None:
    options = libchatbackups.ParseOptions()
    assert options.format is None
    assert options.password is None


def test_unknown_input_raises_library_error(tmp_path) -> None:
    source = tmp_path / "unknown.bin"
    source.write_bytes(b"synthetic bytes that are not a backup")
    with pytest.raises(libchatbackups.LibChatBackupsError) as caught:
        libchatbackups.detect(source)
    assert caught.value.code == "format.unknown"
    assert caught.value.message
    assert isinstance(caught.value.diagnostics, list)
