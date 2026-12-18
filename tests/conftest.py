import os
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))


def _command(name: str) -> list[str]:
    """Use the installed npm shims in CI, or run the local Node.js client."""
    if override := os.environ.get("LCB_BINARY"):
        cli = Path(override).absolute()
        if name != "lcb":
            cli = cli.with_name(name + cli.suffix)
        if not cli.is_file():
            pytest.fail(f"Missing installed command: {cli}")
        return [str(cli)]
    package = Path(__file__).resolve().parents[1] / "bindings" / "node"
    script = "cli.js" if name == "lcb" else "rikkelivo.js"
    return ["node", str(package / script)]


@pytest.fixture(scope="session")
def lcb() -> list[str]:
    return _command("lcb")


@pytest.fixture(scope="session")
def rikkelivo() -> list[str]:
    return _command("rikkelivo")
