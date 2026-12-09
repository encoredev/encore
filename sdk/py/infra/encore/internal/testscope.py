"""Per-test infrastructure scoping when running under a test runner.

In test mode, each test runs with an isolated ``Scope`` holding its own
instances of databases, object buckets, Redis databases, published Pub/Sub
messages, and secret/config overrides. Resources resolve their handle on each
use via ``Handle`` against the active ``current()`` scope—either one entered
with ``with scope:`` (which propagates across asyncio tasks and
``asyncio.to_thread``) or the process-wide current test managed by the pytest
plugin.

In a system test process (``system()``), the process runs against the live app
test session rather than as a service: published messages are delivered to the
app, and outgoing calls and messages carry the test identifier (``outgoing()``)
so the app's traces and side effects can be correlated back to the test.

Importing this module does not initialize the native runtime, allowing the
pytest plugin to mark the process as a test runner before the runtime is built.
"""

from __future__ import annotations

import contextvars
import sys
import threading
from typing import TYPE_CHECKING, Any, Callable, Generic, Optional, TypeVar

from .lazy import Lazy

if TYPE_CHECKING:
    from opentelemetry.context import Context
    from opentelemetry.trace import SpanContext

    from . import _native

T = TypeVar("T")

#: Error message when a test helper is called outside test mode.
NOT_TESTING = "not running in test mode: run with your test runner or `encore test`"

#: Error message when a system-test helper is called outside a system test suite.
NOT_SYSTEM = (
    "this is not a system test: only tests in a directory with an "
    "encore.systest.json run against the app"
)

_runner = False


def mark_runner() -> None:
    """Mark this process as a test runner so the runtime initializes in test mode.

    Must be called before the native runtime is initialized.
    """
    global _runner
    _runner = True


def runner() -> bool:
    """Return whether this process was marked as a test runner."""
    return _runner


_testing: Optional[bool] = None


def testing() -> bool:
    """Return whether the runtime is in test mode (isolated per-test infrastructure).

    Initializes the runtime if it has not been initialized yet.
    """
    global _testing
    if _testing is None:
        from .runtime import runtime

        _testing = runtime().testing()
    return _testing


_system: Optional[bool] = None


def system() -> bool:
    """Return whether the runtime is executing system tests against the app.

    Initializes the runtime if it has not been initialized yet.
    """
    global _system
    if _system is None:
        from .runtime import runtime

        _system = runtime().system_test()
    return _system


class Scope:
    """Isolated infrastructure, secret overrides, and config overrides for one test.

    Use ``with scope:`` to associate work (such as a background thread started
    by a test) with this test. Infrastructure is released when the scope ends.
    """

    def __init__(
        self, name: Optional[str] = None, *, native: Optional[_native.TestScope] = None
    ) -> None:
        """Create a test scope whose native resources are initialized lazily on first use.

        Args:
            name: Optional test name for diagnostics.
            native: Optional existing native ``TestScope`` handle.
        """
        self._name = name
        self._native = native
        self._ended = False
        self._lock = threading.Lock()
        # Cached native handles created for resources in this test.
        self._handles: dict[object, Any] = {}
        # Decoded config overrides for this test, keyed by config name.
        self._configs: dict[str, Any] = {}
        # Cached (test_field_value, span_context) carried by system test calls.
        self._carry: Optional[tuple[str, Optional[SpanContext]]] = None

    @property
    def name(self) -> Optional[str]:
        """The test's name (its pytest node ID under pytest)."""
        return self._name

    def _core(self) -> _native.TestScope:
        """Return the native ``TestScope``, initializing it on first use."""
        with self._lock:
            if self._ended:
                raise RuntimeError(
                    f"test {self._name!r} has ended and its infrastructure has been released"
                )
            if self._native is None:
                from .runtime import runtime

                self._native = runtime().begin_test(self._name)
            return self._native

    def _carried(self) -> Optional[tuple[str, Optional[SpanContext]]]:
        """Return ``(encore_test_field, span_context)`` for a system test, or ``None``.

        Initializes the native scope if needed so the system test receives its ID.
        """
        carry = self._carry
        if carry is None:
            carried = self._core().carried()
            if carried is None:
                return None
            from ..tracing._context import span_context_from_bytes

            field, span = carried
            carry = self._carry = (
                field,
                span_context_from_bytes(*span) if span is not None else None,
            )
        return carry

    def _handle(self, key: object, make: Callable[[], T]) -> T:
        """Return the cached handle for ``key`` in this test, creating it if absent."""
        handle = self._handles.get(key)
        if handle is None:
            handle = self._handles.setdefault(key, make())
        return handle

    def _end(self) -> None:
        """End the test scope and release its infrastructure."""
        with self._lock:
            self._ended = True
            native, self._native = self._native, None
            self._handles.clear()
            self._configs.clear()
        if native is not None:
            native.end()

    def __enter__(self) -> Scope:
        """Associate code running in this context block with this test."""
        token = _entered.set(self)
        # Store tokens per-context so concurrent asyncio tasks exit cleanly.
        _tokens.set((*_tokens.get(), token))
        return self

    def __exit__(self, *exc: object) -> None:
        """Restore the previous test scope."""
        *rest, token = _tokens.get()
        _tokens.set(tuple(rest))
        _entered.reset(token)

    def __repr__(self) -> str:
        """Return a debug representation with the test name."""
        return f"Scope({self._name!r})"


#: Test scope entered via ``with scope:``.
_entered: contextvars.ContextVar[Optional[Scope]] = contextvars.ContextVar(
    "encore_test_scope", default=None
)

#: Stack of ContextVar tokens for nested ``with scope:`` blocks, innermost last.
_tokens: contextvars.ContextVar[tuple[contextvars.Token[Optional[Scope]], ...]] = (
    contextvars.ContextVar("encore_test_scope_tokens", default=())
)

#: Active process-level test scope managed by the pytest plugin.
_process: Optional[Scope] = None


def begin(name: Optional[str] = None) -> Scope:
    """Begin a new process-level test scope."""
    global _process
    scope = Scope(name)
    _process = scope
    return scope


def end(scope: Scope) -> None:
    """End a test scope started by ``begin()`` and release its infrastructure."""
    global _process
    if _process is scope:
        _process = None
    scope._end()


def current() -> Optional[Scope]:
    """Return the active test scope, or ``None`` if no test is active.

    Prefers an explicit ``with scope:`` context over the process-level test.
    """
    scope = _entered.get()
    if scope is not None and not scope._ended:
        return scope
    scope = _process
    if scope is not None and not scope._ended:
        return scope
    return None


def outgoing(context: Optional[Context] = None) -> Context:
    """Return the OpenTelemetry context to use for outgoing service calls or publishes.

    In a system test, adds the ``encore-test`` Request Context field and (if no
    span is active) the test's span context so the app's work is correlated
    with the test. Outside system tests, returns ``context`` unchanged.
    """
    from opentelemetry import context as context_api

    if context is None:
        context = context_api.get_current()
    if not testing() or not system():
        return context
    scope = current()
    if scope is None:
        return context
    try:
        carried = scope._carried()
    except RuntimeError:
        # Don't fail an outgoing call if the test scope has already ended.
        return context
    if carried is None:
        return context
    from opentelemetry import trace

    from . import reqfields

    field, span = carried
    fields = reqfields.current(context)
    if reqfields.TEST_FIELD not in fields:
        context = reqfields.with_fields(
            {**fields, reqfields.TEST_FIELD: field}, context
        )
    if (
        span is not None
        and not trace.get_current_span(context).get_span_context().is_valid
    ):
        context = trace.set_span_in_context(trace.NonRecordingSpan(span), context)
    return context


def own(context: Optional[Context] = None) -> Optional[Context]:
    """Return the context for recording spans on direct infrastructure operations.

    In a system test, delegates to ``outgoing()`` so database queries and
    bucket operations initiated by test code attach to the test's trace.
    Elsewhere returns ``context`` without triggering runtime initialization.
    """
    if _system is None and f"{__package__}.runtime" not in sys.modules:
        return context
    if not testing() or not system():
        return context
    return outgoing(context)


def scope_for(what: str) -> Optional[Scope]:
    """Return the active test scope for ``what``, or ``None`` outside test mode.

    Raises:
        RuntimeError: If running in test mode outside any active test.
    """
    if not testing():
        return None
    scope = current()
    if scope is None:
        raise RuntimeError(
            f"{what} was used outside a test (for example, at import time or in a "
            "session- or module-scoped pytest fixture). Each test has its own isolated "
            "infrastructure, so no test would observe changes made here. Use it inside "
            "a test or function-scoped fixture, or use testing.Fixture for shared seed "
            'data: `SEEDED = testing.Fixture("seeded", setup=seed)` with '
            "`@pytest.mark.encore(fixture=SEEDED)`."
        )
    return scope


class Handle(Generic[T]):
    """Lazy native handle for a resource—process-wide in production, per-test in tests."""

    def __init__(
        self,
        app: Callable[[], T],
        in_test: Optional[Callable[[Scope], T]] = None,
        *,
        what: str = "",
    ) -> None:
        """Create a resource handle backed by ``app`` and (in test mode) ``in_test``.

        Args:
            app: Factory returning the application-wide handle.
            in_test: Factory returning a per-test handle for a ``Scope``. Pass
                ``None`` when ``app`` derives from another ``Handle`` that
                already resolves the active test scope.
            what: Human-readable resource label for error messages (for
                example, ``"database 'orders'"``).
        """
        self._app = Lazy(app)
        self._make = app
        self._in_test = in_test
        self._what = what

    def get(self) -> T:
        """Return the native handle for the current application or test scope."""
        if not testing():
            return self._app.get()
        if self._in_test is None:
            scope = current()
            if scope is None:
                # Let the underlying Handle produce the error message.
                return self._make()
            return scope._handle(self, self._make)
        scope = scope_for(self._what)
        if scope is None:
            # Not in test mode after all; use the application handle.
            return self._app.get()
        in_test = self._in_test
        return scope._handle(self, lambda: in_test(scope))
