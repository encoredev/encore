"""Initialization is deferred, cached, and shared across concurrent callers."""

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import pytest

from encore.internal.lazy import Lazy


def test_concurrent_initialization() -> None:
    calls = 0
    start = Barrier(8)

    def initialize() -> object:
        nonlocal calls
        calls += 1
        return object()

    handle = Lazy(initialize)
    assert calls == 0

    def resolve(_: int) -> object:
        start.wait(timeout=5)
        return handle.get()

    with ThreadPoolExecutor(max_workers=8) as pool:
        values = list(pool.map(resolve, range(8)))
    assert calls == 1
    assert all(value is values[0] for value in values)


def test_none_is_cached() -> None:
    calls = 0

    def initialize() -> None:
        nonlocal calls
        calls += 1

    handle = Lazy(initialize)
    assert handle.get() is None
    assert handle.get() is None
    assert calls == 1


def test_failed_resolution_can_be_retried() -> None:
    values = iter([ValueError("not ready"), object()])

    def initialize() -> object:
        value = next(values)
        if isinstance(value, Exception):
            raise value
        return value

    handle = Lazy(initialize)
    with pytest.raises(ValueError, match="not ready"):
        handle.get()
    resolved = handle.get()
    assert handle.get() is resolved
