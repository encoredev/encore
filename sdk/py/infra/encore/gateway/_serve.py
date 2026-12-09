"""Gateway serving loop and middleware hook dispatcher.

Registers middleware with the native gateway runtime and dispatches hook events
onto the application's asyncio event loop.

A background thread pulls batches of hook events from the native host (releasing
the GIL while waiting) and schedules them on the event loop. For each
``(middleware, request)`` pair, events execute sequentially in a lane in arrival
order while different lanes run concurrently. ``request`` and ``response``
events report back to the host as soon as the hook returns, raises, or times
out.
"""

from __future__ import annotations

import asyncio
import json
import logging
import signal
import threading
import time
from datetime import datetime, timedelta, timezone
from typing import Any, Awaitable, Callable, Optional, Sequence

from opentelemetry import context as otel_context
from opentelemetry import trace
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags, TraceState

from ..errs import APIError
from ..internal import reqfields
from . import (
    Completed,
    GatewayError,
    Middleware,
    Rejection,
    Request,
    Response,
    _check_setting,
    _Lane,
    reject,
)

logger = logging.getLogger("encore.gateway")

#: Hook method names mapped to gateway core Interest JSON names.
_CORE_HOOKS = {
    "on_request": "request",
    "on_request_body": "requestBody",
    "on_response": "response",
    "on_response_body": "responseBody",
    "on_complete": "complete",
}

#: Fields exposed to middleware lazily via native bindings. Cookies are parsed
#: from ``Cookie`` headers on demand so requests whose middleware never reads
#: cookies avoid parsing overhead.
_READS = {"headers": ["*"], "query": ["*"], "cookies": [], "responseHeaders": ["*"]}

#: Maximum events fetched per pull and pull wait timeout in seconds.
_PULL_MAX = 64
_PULL_TIMEOUT = 1.0

_serving = threading.Lock()
_served = False


def span_context(traceparent: Optional[str], tracestate: Optional[str]) -> SpanContext:
    """Parse W3C ``traceparent`` and ``tracestate`` headers into a ``SpanContext``.

    Returns ``INVALID_SPAN_CONTEXT`` if ``traceparent`` is missing or malformed.
    """
    invalid = trace.INVALID_SPAN_CONTEXT
    if not traceparent:
        return invalid
    parts = traceparent.strip().split("-")
    if len(parts) < 4 or len(parts[1]) != 32 or len(parts[2]) != 16:
        return invalid
    try:
        trace_id, span_id, flags = (
            int(parts[1], 16),
            int(parts[2], 16),
            int(parts[3][:2], 16),
        )
    except ValueError:
        return invalid
    if trace_id == 0 or span_id == 0:
        return invalid
    state = TraceState.from_header([tracestate]) if tracestate else TraceState()
    return SpanContext(
        trace_id=trace_id,
        span_id=span_id,
        is_remote=True,
        trace_flags=TraceFlags(flags),
        trace_state=state,
    )


def _spec(mw: Middleware) -> str:
    """Serialize ``mw`` to the JSON specification expected by gateway registration."""
    interest: dict[str, Any] = {
        "hooks": [_CORE_HOOKS[h] for h in mw._hooks()],
        "reads": _READS,
    }
    if mw.match is not None:
        interest["match"] = mw.match._to_json()
    spec: dict[str, Any] = {
        "name": mw._name(),
        "interest": interest,
        "timeoutMs": max(1, int(mw.timeout / timedelta(milliseconds=1))),
        "onError": mw.on_error.value,
    }
    return json.dumps(spec)


def _check(middleware: Sequence[object]) -> list[Middleware]:
    """Validate middleware passed to [serve] before handing them to the native gateway."""
    if not middleware:
        raise GatewayError("gateway.serve takes at least one Middleware")
    seen: set[str] = set()
    checked = []
    for i, mw in enumerate(middleware):
        if not isinstance(mw, Middleware):
            raise GatewayError(
                f"gateway.serve takes Middleware instances; argument {i} is a "
                f"{type(mw).__name__}"
                + (": instantiate it, as Auth()" if isinstance(mw, type) else "")
            )
        name = mw._name()
        where = type(mw).__qualname__
        try:
            _check_setting("name", name, f"{where}'s name")
            for attr in ("match", "timeout", "on_error"):
                _check_setting(attr, getattr(mw, attr), f"{where}.{attr}")
        except (TypeError, ValueError) as exc:
            raise GatewayError(str(exc)) from exc
        if not mw._hooks():
            raise GatewayError(
                f"middleware {name!r} ({where}) defines no hook: define one of "
                f"{', '.join(_CORE_HOOKS)} as an async method"
            )
        if name in seen:
            raise GatewayError(
                f"two middleware are named {name!r}: set `name` on one of them"
            )
        seen.add(name)
        checked.append(mw)
    return checked


def _native() -> Any:
    """Return the native gateway runtime bindings."""
    from ..internal.runtime import _native as native

    if not hasattr(native, "gateway_register"):
        raise GatewayError(
            "this process is not running the gateway variant of the Encore runtime; "
            'add a "gateway" section to encore.service.json so Encore starts it with '
            "ENCORE_GATEWAY_LISTEN"
        )
    return native


class _Registered:
    """Registered middleware metadata cached for dispatch."""

    __slots__ = ("mw", "name", "hooks", "timeout")

    def __init__(self, mw: Middleware) -> None:
        self.mw = mw
        self.name = mw._name()
        self.hooks = frozenset(mw._hooks())
        self.timeout = mw.timeout.total_seconds()


class _Dispatcher:
    """Dispatches native gateway hook events to middleware on ``loop``."""

    def __init__(
        self, loop: asyncio.AbstractEventLoop, native: Any, mws: dict[int, _Registered]
    ) -> None:
        self._loop = loop
        self._native = native
        self._mws = mws
        self._lanes: dict[tuple[int, int], _Lane] = {}
        self._running: set[asyncio.Task[None]] = set()
        self.closed: asyncio.Future[None] = loop.create_future()

    def pull(self) -> None:
        """Pull event batches from the native host until it closes (runs in a thread)."""
        backoff = 0.01
        while True:
            try:
                events = self._native.gateway_next(_PULL_MAX, _PULL_TIMEOUT)
            except Exception:
                logger.exception("failed to pull gateway middleware events")
                time.sleep(backoff)
                backoff = min(2 * backoff, 1.0)
                continue
            backoff = 0.01
            try:
                if events is None:
                    self._loop.call_soon_threadsafe(self._close)
                    return
                if events:
                    self._loop.call_soon_threadsafe(self._deliver, events)
            except RuntimeError:
                # The loop is closed; stop pulling.
                return

    def _close(self) -> None:
        if not self.closed.done():
            self.closed.set_result(None)

    def _deliver(self, events: list[Any]) -> None:
        for event in events:
            key = (event.middleware, event.request)
            lane = self._lanes.get(key)
            if lane is None:
                lane = self._lanes[key] = _Lane()
            lane.events.append(event)
            if not lane.running:
                lane.running = True
                task = self._loop.create_task(self._run(key, lane))
                self._running.add(task)
                task.add_done_callback(self._running.discard)

    async def drained(self) -> None:
        """Wait for all active lanes to finish processing their queued events."""
        while self._running:
            await asyncio.gather(*self._running, return_exceptions=True)

    async def _run(self, key: tuple[int, int], lane: _Lane) -> None:
        try:
            while lane.events:
                event = lane.events.popleft()
                if event.kind == "finish":
                    self._lanes.pop(key, None)
                await self._handle(lane, event)
        finally:
            lane.running = False

    async def _handle(self, lane: _Lane, event: Any) -> None:
        reg = self._mws.get(event.middleware)
        if reg is None:
            if event.event_id:
                self._answer(
                    self._native.gateway_fail,
                    event.event_id,
                    "request" if event.kind == "request" else "response",
                    f"no middleware is registered with id {event.middleware}",
                    False,
                )
            return
        kind = event.kind
        if kind == "request":
            req = Request._new(reg.name, event.request, event.view, lane)
            lane.request = req
            if event.event_id:
                await self._on_request(reg, req, event.event_id)
        elif kind in ("request_body", "response_body"):
            hook = "on_request_body" if kind == "request_body" else "on_response_body"
            if hook in reg.hooks:
                req = self._request(reg, lane, event.request)
                method = getattr(reg.mw, hook)
                await self._guard(
                    reg, hook, req, lambda: method(req, event.chunk, event.end)
                )
        elif kind == "response":
            req = self._request(reg, lane, event.request)
            await self._on_response(reg, req, event)
        elif kind == "complete":
            if "on_complete" in reg.hooks:
                req = Request._new(reg.name, event.request, event.view, lane)
                done = _completed(req, event.completed)
                await self._guard(
                    reg, "on_complete", req, lambda: reg.mw.on_complete(done)
                )
        elif kind == "finish":
            lane.request = None
            lane.state = None

    def _request(self, reg: _Registered, lane: _Lane, request_id: int) -> Request:
        """Return the lane's Request, creating a minimal ID-only Request if needed."""
        if lane.request is None:
            lane.request = Request._new(reg.name, request_id, None, lane)
        return lane.request

    def _remaining(self, reg: _Registered, event_id: int) -> Optional[float]:
        """Return remaining timeout budget in seconds, or ``None`` if the gateway stopped waiting."""
        waited = self._native.gateway_waited(event_id)
        return None if waited is None else reg.timeout - waited

    def _timed_out(self, reg: _Registered, hook: str, event_id: int) -> None:
        self._answer(
            self._native.gateway_fail,
            event_id,
            hook,
            f"exceeded timeout of {reg.timeout}s",
            "timeout",
        )

    async def _on_request(self, reg: _Registered, req: Request, event_id: int) -> None:
        native = self._native
        if "on_request" not in reg.hooks:
            self._answer(native.gateway_continue, event_id, [], [], [], 0)
            return
        remaining = self._remaining(reg, event_id)
        if remaining is None:
            # The gateway already moved on; skip running the hook.
            return
        if remaining <= 0:
            self._timed_out(reg, "request", event_id)
            return
        before = _Before(req)
        req._deciding = True
        taken = False
        try:
            await _within(_traced(req, reg.mw.on_request(req)), remaining)
        except Rejection as rej:
            taken = self._respond(event_id, rej)
        except APIError as err:
            taken = self._respond(event_id, reject(err.code, err.message))
        except _TimedOut:
            self._timed_out(reg, "request", event_id)
        except asyncio.CancelledError:
            self._answer(native.gateway_fail, event_id, "request", "cancelled", "panic")
            before.restore(req)
            raise
        except Exception as exc:
            _log_failure(reg, "on_request", req, exc)
            self._answer(
                native.gateway_fail, event_id, "request", _describe(exc), "error"
            )
        else:
            taken = self._answer(
                native.gateway_continue,
                event_id,
                req._edits,
                req._changes,
                req._attributes,
                req._skip,
            )
        finally:
            req._deciding = False
        if not taken:
            # Failed, timed out, or answered too late: roll back edits so later
            # hooks see the same state as the gateway.
            before.restore(req)

    async def _on_response(self, reg: _Registered, req: Request, event: Any) -> None:
        native = self._native
        if "on_response" not in reg.hooks:
            self._answer(native.gateway_response_edits, event.event_id, [])
            return
        remaining = self._remaining(reg, event.event_id)
        if remaining is None:
            return
        if remaining <= 0:
            self._timed_out(reg, "response", event.event_id)
            return
        state = req._lane.state
        resp = Response._new(reg.name, event)
        resp._editing = True
        taken = False
        try:
            await _within(_traced(req, reg.mw.on_response(req, resp)), remaining)
        except _TimedOut:
            self._timed_out(reg, "response", event.event_id)
        except asyncio.CancelledError:
            self._answer(
                native.gateway_fail, event.event_id, "response", "cancelled", "panic"
            )
            req._lane.state = state
            raise
        except Exception as exc:
            _log_failure(reg, "on_response", req, exc)
            self._answer(
                native.gateway_fail, event.event_id, "response", _describe(exc), "error"
            )
        else:
            taken = self._answer(
                native.gateway_response_edits, event.event_id, resp._edits
            )
        finally:
            resp._editing = False
        if not taken:
            # Restore the previous state reference; in-place mutations remain.
            req._lane.state = state

    def _respond(self, event_id: int, rej: Rejection) -> bool:
        return self._answer(
            self._native.gateway_respond,
            event_id,
            rej.status,
            rej.code.value if rej.code is not None else None,
            rej.message,
            rej.headers,
            rej.body if rej.code is None else None,
        )

    def _answer(self, answer: Callable[..., bool], *args: Any) -> bool:
        """Send a hook outcome to the gateway; returns ``False`` if it is no longer waiting."""
        try:
            return bool(answer(*args))
        except Exception:
            logger.exception("failed to send middleware hook result")
            return False

    async def _guard(
        self,
        reg: _Registered,
        hook: str,
        req: Request,
        call: Callable[[], Awaitable[None]],
    ) -> None:
        """Run a fire-and-forget hook and log any unhandled exception."""
        try:
            await _traced(req, call())
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            _log_failure(reg, hook, req, exc)


class _Before:
    """Snapshot of request state before ``on_request`` for rollback on failure.

    Restores header edits, Request Context fields, and the previous ``state``
    object reference (without deep-copying ``state``; see ``Request.state``).
    """

    __slots__ = ("state", "fields", "overrides")

    def __init__(self, req: Request) -> None:
        self.state = req._lane.state
        self.fields = dict(req._fields)
        self.overrides = (
            None
            if req._overrides is None
            else {name: list(values) for name, values in req._overrides.items()}
        )

    def restore(self, req: Request) -> None:
        req._lane.state = self.state
        # Mutate in place so contexts copied from the hook see the rollback.
        req._fields.clear()
        req._fields.update(self.fields)
        req._overrides = self.overrides
        req._edits = []
        req._changes = []
        req._attributes = []
        req._skip = 0


async def _traced(req: Request, hook: Awaitable[None]) -> None:
    """Await ``hook`` with the request's trace and Request Context attached."""
    context = reqfields.with_live_fields(req._fields)
    sc = req.span_context
    if sc.is_valid:
        context = trace.set_span_in_context(NonRecordingSpan(sc), context)
    token = otel_context.attach(context)
    try:
        await hook
    finally:
        otel_context.detach(token)


class _TimedOut(Exception):
    """Internal sentinel raised when a hook exceeds its timeout."""


async def _within(hook: Awaitable[None], timeout: float) -> None:
    """Await ``hook`` for at most ``timeout`` seconds, raising ``_TimedOut`` on expiry.

    Uses a dedicated sentinel instead of ``asyncio.TimeoutError`` (which aliases
    ``TimeoutError`` in Python 3.11+) so timeouts raised by the hook itself
    propagate as ordinary hook errors rather than being misclassified as a hook
    deadline expiry.
    """
    task = asyncio.ensure_future(hook)
    try:
        done, _ = await asyncio.wait((task,), timeout=timeout)
    except asyncio.CancelledError:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        raise
    if done:
        return await task
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)
    raise _TimedOut()


def _completed(req: Request, done: Any) -> Completed:
    return Completed(
        request=req,
        status=done.status or None,
        rejected_by=done.rejected_by,
        error=done.error,
        received=datetime.fromtimestamp(
            done.received_unix_nanos / 1e9, tz=timezone.utc
        ),
        duration=timedelta(microseconds=done.duration_nanos / 1e3),
        upstream_duration=(
            timedelta(microseconds=done.upstream_duration_nanos / 1e3)
            if done.upstream_duration_nanos is not None
            else None
        ),
        request_body_size=done.request_body_size,
        response_body_size=done.response_body_size,
    )


def _describe(exc: BaseException) -> str:
    message = str(exc)
    return f"{type(exc).__name__}: {message}" if message else type(exc).__name__


def _log_failure(reg: _Registered, hook: str, req: Request, exc: BaseException) -> None:
    logger.error(
        "middleware %s hook %s raised %s",
        reg.name,
        hook,
        _describe(exc),
        exc_info=exc,
        extra={"middleware": reg.name, "hook": hook},
    )


def _handle_sigterm(loop: asyncio.AbstractEventLoop) -> Optional[Callable[[], None]]:
    """Install a loop-based SIGTERM handler while the gateway is serving.

    Avoids blocking the event loop during shutdown: the first SIGTERM begins
    graceful shutdown, and subsequent ones force cleanup. Returns a callback to
    restore the previous handler, or ``None`` if loop signal handlers are
    unsupported.
    """
    if threading.current_thread() is not threading.main_thread():
        return None
    from .. import shutdown

    before = signal.getsignal(signal.SIGTERM)
    told = False

    def on_sigterm() -> None:
        nonlocal told
        if not told:
            told = True
            logger.info("received SIGTERM; draining gateway before stopping")
            shutdown.begin()
        else:
            try:
                shutdown.force_cleanup()
            except shutdown.ShutdownError:
                pass

    try:
        loop.add_signal_handler(signal.SIGTERM, on_sigterm)
    except (NotImplementedError, RuntimeError):
        return None

    def restore() -> None:
        loop.remove_signal_handler(signal.SIGTERM)
        signal.signal(signal.SIGTERM, before)

    return restore


async def serve(middleware: Sequence[object]) -> None:
    global _served
    checked = _check(middleware)
    native = _native()
    with _serving:
        if _served:
            raise GatewayError("gateway.serve() can only be called once per process")
        _served = True

    from .. import shutdown
    from ..internal.runtime import EncoreError, runtime

    mws: dict[int, _Registered] = {}
    try:
        for mw in checked:
            mws[native.gateway_register(_spec(mw))] = _Registered(mw)
        listen = native.gateway_serve(runtime())
    except EncoreError as exc:
        raise GatewayError(str(exc)) from exc
    logger.debug("serving gateway on %s", listen)

    loop = asyncio.get_running_loop()
    dispatcher = _Dispatcher(loop, native, mws)
    restore = _handle_sigterm(loop)
    puller = threading.Thread(
        target=dispatcher.pull, name="encore-gateway", daemon=True
    )
    puller.start()
    try:
        await dispatcher.closed
        await dispatcher.drained()
    finally:
        if restore is not None:
            restore()
    dropped = native.gateway_dropped()
    if dropped:
        logger.warning(
            "dropped %d body chunks and completions because middleware could not keep up",
            dropped,
        )
    if shutdown.phase() is not shutdown.ShutdownPhase.NOT_STARTED:
        result = await shutdown.completed()
        if result is not shutdown.ShutdownResult.SUCCESS:
            raise SystemExit(1)
