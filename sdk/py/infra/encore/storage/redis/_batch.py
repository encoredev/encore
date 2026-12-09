"""Pipelines and transactions: commands queued, then sent in one round trip.

A batch's command families are the database's own, run against a native batch
handle: each command method on it queues its command and returns its index
rather than running it. Calling a family command on a batch starts the
command's coroutine, which builds and checks its arguments and queues the
command, and stops it where it waits for the reply. ``execute()`` sends the
batch and resumes each coroutine with its reply, which decodes it exactly as
the command run alone would. The queued forms are the run forms, so the two
cannot differ.
"""

from __future__ import annotations

from collections.abc import Callable, Coroutine, Generator
from typing import Any, Generic, TypeVar

from ...internal.runtime import EncoreError, _native
from ...tracing._context import active_ctx_bytes

T = TypeVar("T")
I = TypeVar("I")  # noqa: E741 - a command family's interface

__all__ = ["BatchError", "Queued", "Queue"]


class BatchError(EncoreError):
    """A batch some of whose commands failed.

    The others ran: a pipeline is not atomic, and Redis does not roll a
    transaction back when one of its commands fails as it runs.

    Attributes:
        results: Each command's result, in the order queued: its value, or the
            exception it failed with.
    """

    def __init__(self, results: list[Any]) -> None:
        failed = sum(isinstance(r, BaseException) for r in results)
        first = next(r for r in results if isinstance(r, BaseException))
        super().__init__(f"{failed} of {len(results)} commands failed: {first}")
        self.results = results


class _Pending:
    """What a queued command's coroutine waits on: the reply ``execute()`` resumes it with."""

    __slots__ = ("index",)

    def __init__(self, index: int) -> None:
        self.index = index

    def __await__(self) -> Generator[_Pending, Any, Any]:
        return (yield self)


class _BatchHandle:
    """A native batch handle whose command methods return a :class:`_Pending` for the index of the command they queued."""

    def __init__(self, native: _native.RedisDatabase) -> None:
        self._native = native

    def __getattr__(self, name: str) -> Callable[..., _Pending]:
        method = getattr(self._native, name)

        def queue(*args: Any, **kwargs: Any) -> _Pending:
            index = method(*args, **kwargs)
            if not isinstance(index, int):
                raise TypeError(f"{name} can't be queued")
            return _Pending(index)

        return queue


class Queued(Generic[T]):
    """A command queued on a pipeline or a transaction, and its result once the batch has run."""

    _UNSET: Any = object()

    def __init__(self, coroutine: Coroutine[Any, Any, T], index: int) -> None:
        self._coroutine = coroutine
        self._index = index
        self._value: Any = Queued._UNSET
        self._error: BaseException | None = None

    @property
    def value(self) -> T:
        """The command's result, decoded as the command run alone decodes it.

        Raises:
            RuntimeError: The batch has not run, or failed or was cancelled
                before the command's reply arrived.
            ServerError: The server rejected the command.
            Exception: Whatever decoding the reply raised.
        """
        if self._error is not None:
            raise self._error
        if self._value is Queued._UNSET:
            raise RuntimeError("the batch the command is queued on has not run")
        return self._value

    def _resolve(self, reply: Any) -> Any:
        """Resumes the command with its reply, returning its result, or the exception it raised."""
        try:
            if isinstance(reply, BaseException):
                self._coroutine.throw(reply)
            else:
                self._coroutine.send(reply)
        except StopIteration as done:
            self._value = done.value
            return done.value
        except BaseException as err:  # noqa: BLE001 - kept for .value
            self._error = err
            return err
        self._coroutine.close()
        self._error = RuntimeError("the command waited for more than its reply")
        return self._error

    def _abandon(self) -> None:
        self._coroutine.close()

    def _fail(self, cause: BaseException) -> None:
        """Ends the command without its reply: the batch failed or was cancelled once it may have been sent."""
        self._coroutine.close()
        error = RuntimeError(
            "the batch the command is queued on failed or was cancelled: "
            "whether the command ran is unknown"
        )
        error.__cause__ = cause
        self._error = error


class _QueuedCommand:
    """A family command on a batch: calling it queues the command."""

    def __init__(self, command: Any, batch: _Batch) -> None:
        self._command = command
        self._batch = batch

    def __getitem__(self, value_type: Any) -> _QueuedCommand:
        return _QueuedCommand(self._command[value_type], self._batch)

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        coroutine = self._command(*args, **kwargs)
        # A command built up before it runs, bitfield's: it queues itself.
        queue_on = getattr(coroutine, "_queue_on", None)
        if queue_on is not None:
            queue_on(self._batch._queue)
            return coroutine
        if not isinstance(coroutine, Coroutine):
            raise TypeError("this command can't be queued: it runs on its own")
        try:
            pending = coroutine.send(None)
        except StopIteration:
            raise TypeError(
                "this command can't be queued: it sends no command"
            ) from None
        except BaseException:
            coroutine.close()
            raise
        if not isinstance(pending, _Pending):
            coroutine.close()
            raise TypeError("this command can't be queued: it waits on something else")
        queued: Queued[Any] = Queued(coroutine, pending.index)
        self._batch._queued.append(queued)
        return queued


class Queue(Generic[I]):
    """A command family on a pipeline or a transaction: its commands, called as they are on the database, queue the command and return a :class:`Queued` holding its result once the batch runs.

    A blocking command, a scan or a subscription can't be queued.
    """

    def __init__(self, family: I, batch: _Batch) -> None:
        self._family = family
        self._batch = batch

    def __getattr__(self, name: str) -> _QueuedCommand:
        return _QueuedCommand(getattr(self._family, name), self._batch)


class _Batch:
    """What pipelines and transactions share: a native batch, the commands queued on it, and running them."""

    def __init__(self, native: _native.RedisDatabase) -> None:
        self._native = native
        self._handle = _BatchHandle(native)
        self._queued: list[Queued[Any]] = []

    def _get_handle(self) -> Any:
        return self._handle

    def _queue(self, run: Callable[[], Coroutine[Any, Any, Any]]) -> Queued[Any]:
        """Queues the command `run` sends, as a family command is queued."""
        return _QueuedCommand(run, self)()

    def __len__(self) -> int:
        return len(self._queued)

    async def _run(self, atomic: bool) -> list[Any] | None:
        queued, self._queued = self._queued, []
        try:
            replies = await self._native.execute_batch(
                atomic, source=active_ctx_bytes()
            )
        except BaseException as err:
            # The commands may have run: no Queued is left saying it hasn't.
            for q in queued:
                q._fail(err)
            raise
        if replies is None:
            for q in queued:
                q._abandon()
            return None
        results = [q._resolve(reply) for q, reply in zip(queued, replies)]
        if any(isinstance(r, BaseException) for r in results):
            raise BatchError(results)
        return results
