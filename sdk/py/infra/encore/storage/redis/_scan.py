"""SCAN iterators: the cursor forms, followed until the server is done."""

from __future__ import annotations

from collections.abc import AsyncIterator
from typing import Any, Generic, TypeVar

from ._values import T, U

R = TypeVar("R")


class ScanIter(Generic[T]):
    """An iteration over what a cursor scan returns, a batch per round trip.

    As with Redis's own SCAN, an element present for the whole iteration is
    returned at least once, possibly more, and one added or removed during it
    may or may not be. Use ``[T]`` to decode values as T.
    """

    def __init__(self, scan: Any, items: Any) -> None:
        self._scan = scan
        self._items = items

    def __getitem__(self, value_type: type[U]) -> ScanIter[U]:
        return ScanIter(self._scan[value_type], self._items)

    async def __call__(
        self, key: str, *, pattern: str | None = None, count: int | None = None
    ) -> AsyncIterator[Any]:
        cursor = 0
        while True:
            cursor, batch = await self._scan(key, cursor, pattern=pattern, count=count)
            for item in self._items(batch):
                yield item
            if cursor == 0:
                return
