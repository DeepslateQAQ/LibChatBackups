from pathlib import Path

import pytest

pytest.importorskip(
    "libchatbackups",
    reason="build the extension first: maturin develop (from bindings/python)",
)

FIXTURES = Path(__file__).resolve().parents[3] / "tests" / "fixtures"


@pytest.fixture(scope="session")
def chatgpt_parts() -> Path:
    return FIXTURES / "chatgpt-parts"
