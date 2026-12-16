"""Console entry points that delegate to the Rust CLI."""

from __future__ import annotations

import sys

from ._native import run_cli


def main() -> None:
    """Run the shared Rust CLI with ``sys.argv`` and exit with its code."""
    sys.exit(run_cli(sys.argv))


if __name__ == "__main__":
    main()
