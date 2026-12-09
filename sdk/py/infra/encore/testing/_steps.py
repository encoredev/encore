"""Report source statements as browser steps during system tests.

Encore proxies a system test's browser protocol to observe actions such as
clicks, keystrokes, and navigations. To attribute those actions back to test
code, adapters report each test statement as a **step** (with source text and
location) to the browser session over HTTP. Everything the browser does between
a step's begin and end is grouped under that statement.

Step reporting uses the standard library synchronously so the begin call
completes before the browser command is sent. Reporting errors are silently
ignored so they never fail a test.
"""

from __future__ import annotations

import ast
import json
import linecache
import os
import sys
import urllib.error
import urllib.request
from types import FrameType
from typing import Any, Optional

#: Timeout in seconds for sending a step begin/end notification to the session.
_TIMEOUT = 5.0

#: Maximum length of a formatted source statement used as a step name.
_SHOWN = 120

#: Direct HTTP opener bypassing environment proxies for the local session.
_opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class Reporter:
    """Report browser steps for a single test to its session."""

    def __init__(self, steps_url: str) -> None:
        """Initialize a reporter targeting ``steps_url`` (empty disables reporting)."""
        self._url = steps_url.rstrip("/")
        # Set once the session has not answered: nothing more is reported.
        self._gone = not self._url

    def begin(self, name: str, file: str = "", line: int = 0) -> Optional[str]:
        """Report the start of step ``name`` at ``file:line``.

        Blocks until the session acknowledges the step and returns its step ID,
        or ``None`` if reporting is disabled or unavailable.
        """
        params: dict[str, Any] = {"name": name}
        if file:
            params["file"] = file
            if line:
                params["line"] = line
        answer = self._send("stepBegin", params)
        id = answer.get("id") if isinstance(answer, dict) else None
        return id if isinstance(id, str) else None

    def end(self, id: Optional[str], error: Optional[str] = None) -> None:
        """Report the end of step ``id``, with ``error`` if it failed."""
        if id is None:
            return
        params: dict[str, Any] = {"id": id}
        if error:
            params["error"] = error
        self._send("stepEnd", params)

    def _send(self, command: str, params: dict[str, Any]) -> Any:
        if self._gone:
            return None
        request = urllib.request.Request(
            f"{self._url}/{command}",
            data=json.dumps(params).encode(),
            headers={"content-type": "application/json"},
            method="POST",
        )
        try:
            with _opener.open(request, timeout=_TIMEOUT) as response:
                return json.loads(response.read() or b"null")
        except (OSError, ValueError, urllib.error.URLError):
            # The browser has ended, or is not Encore's: the test goes on.
            self._gone = True
            return None


def said(error: BaseException) -> str:
    """Return a single-line summary of ``error`` for a failed step.

    Uses the first line of ``str(error)`` (or the exception class name if
    empty); full details remain in the test failure output.
    """
    text = str(error).strip()
    return text.splitlines()[0] if text else type(error).__name__


#: Directory prefixes belonging to Encore's testing package rather than user tests.
_NOT_THE_TEST = (os.path.dirname(os.path.abspath(__file__)) + os.sep,)

#: Library path fragments skipped when searching the call stack for test code.
_BETWEEN = (
    f"{os.sep}playwright{os.sep}",
    f"{os.sep}pytest_playwright{os.sep}",
    f"{os.sep}pytest_playwright_asyncio{os.sep}",
    f"{os.sep}_pytest{os.sep}",
    f"{os.sep}pluggy{os.sep}",
    f"{os.sep}pytest_asyncio{os.sep}",
    f"{os.sep}asyncio{os.sep}",
    f"{os.sep}greenlet{os.sep}",
    f"{os.sep}contextlib.py",
)


def is_test_code(file: str) -> bool:
    """Return whether ``file`` appears to be user test code.

    Excludes this package, browser automation libraries, and test runners.
    """
    if not file or (file.startswith("<") and file.endswith(">")):
        return False
    if file.startswith(_NOT_THE_TEST):
        return False
    return not any(part in file for part in _BETWEEN)


def caller(frame: Optional[FrameType] = None) -> tuple[str, int]:
    """Return ``(file, line)`` of the innermost user test frame.

    Walks outward starting from ``frame`` (or this function's caller). Returns
    ``("", 0)`` if no test frame is found.
    """
    at = frame if frame is not None else sys._getframe(1)
    while at is not None:
        file = at.f_code.co_filename
        if is_test_code(file):
            return file, at.f_lineno
        at = at.f_back
    return "", 0


#: Cached AST statements per file, keyed by path and modification time.
_parsed: dict[str, tuple[float, list[ast.stmt]]] = {}


def _statements(file: str) -> list[ast.stmt]:
    """Return all AST statements in ``file``, cached by modification time."""
    try:
        modified = os.stat(file).st_mtime
    except OSError:
        return []
    cached = _parsed.get(file)
    if cached is not None and cached[0] == modified:
        return cached[1]
    statements: list[ast.stmt] = []
    try:
        with open(file, "rb") as source:
            tree = ast.parse(source.read(), filename=file)
        statements = [node for node in ast.walk(tree) if isinstance(node, ast.stmt)]
    except (OSError, SyntaxError, ValueError):
        pass
    _parsed[file] = (modified, statements)
    return statements


def statement(file: str, line: int) -> Optional[str]:
    """Return the source statement at ``file:line`` formatted on one line.

    Joins multiline statements and uses only the header line(s) for compound
    statements such as ``with``. Returns ``None`` if the source cannot be read.
    """
    if not file or line <= 0:
        return None
    found: Optional[ast.stmt] = None
    for node in _statements(file):
        end = getattr(node, "end_lineno", None) or node.lineno
        if not node.lineno <= line <= end:
            continue
        # The innermost: the one that begins last, and ends first.
        if found is None or node.lineno >= found.lineno:
            found = node
    first, last = line, line
    if found is not None:
        first = found.lineno
        last = getattr(found, "end_lineno", None) or found.lineno
        body = getattr(found, "body", None)
        if isinstance(body, list) and body and isinstance(body[0], ast.stmt):
            # A statement that holds others is its own first lines.
            last = max(first, min(last, body[0].lineno - 1))
    text = ""
    for at in range(first, last + 1):
        part = linecache.getline(file, at).strip()
        if not part:
            continue
        # Joined as it would be written on one line: nothing after an
        # opening bracket or before a closing one, where a line was broken.
        if text.endswith(("(", "[", "{")) or part.startswith((")", "]", "}", ".")):
            if text.endswith(",") and part.startswith((")", "]", "}")):
                text = text[:-1]
            text += part
        else:
            text += " " + part if text else part
    if not text:
        return None
    # What is awaited is the statement: the keyword says nothing of it.
    if text.startswith("await "):
        text = text[len("await ") :]
    if len(text) > _SHOWN:
        text = text[: _SHOWN - 1] + "…"
    return text
