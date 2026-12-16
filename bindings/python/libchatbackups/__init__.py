"""Python bindings for LibChatBackups.

The extension lives in ``libchatbackups._native``. All functions are
synchronous and accept path-like objects, bytes, or in-memory file lists.
"""

from ._native import (
    Document,
    LibChatBackupsError,
    ParseOptions,
    Plan,
    WriteOptions,
    __version__,
    convert,
    detect,
    formats,
    parse,
    prepare,
    run_cli,
    write,
)

__all__ = [
    "Document",
    "LibChatBackupsError",
    "ParseOptions",
    "Plan",
    "WriteOptions",
    "__version__",
    "convert",
    "detect",
    "formats",
    "parse",
    "prepare",
    "run_cli",
    "write",
]
