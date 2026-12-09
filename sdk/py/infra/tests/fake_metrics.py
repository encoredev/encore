"""Fake runtime meters, recording what crosses to them."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Callable, Optional, Sequence


@dataclass
class FakeInstrument:
    id: int
    registration: tuple
    records: list[tuple[float, Any, Optional[bytes]]] = field(default_factory=list)

    def record(self, value, attrs=None, span=None) -> None:
        self.records.append((value, attrs, span))


@dataclass
class FakeMeters:
    instruments: list[FakeInstrument] = field(default_factory=list)
    collect: Optional[Callable[[], list]] = None

    def instrument(
        self,
        scope_name: str,
        scope_version: Optional[str],
        scope_schema_url: Optional[str],
        scope_attrs: Any,
        kind: str,
        name: str,
        unit: str,
        description: str,
        boundaries: Optional[Sequence[float]],
    ) -> FakeInstrument:
        registration = (
            scope_name,
            scope_version,
            scope_schema_url,
            scope_attrs,
            kind,
            name,
            unit,
            description,
            boundaries,
        )
        inst = FakeInstrument(len(self.instruments), registration)
        self.instruments.append(inst)
        return inst

    def set_collector(self, collect) -> None:
        self.collect = collect
