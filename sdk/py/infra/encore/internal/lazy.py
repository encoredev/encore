"""Thread-safe initialization for runtime resource handles."""

from threading import Lock
from typing import Callable, Generic, TypeVar

T = TypeVar("T")


class Lazy(Generic[T]):
    """A thread-safe cache of the first successful factory result.

    None is cached like any other result. Failed initialization can be retried.
    """

    def __init__(self, factory: Callable[[], T]) -> None:
        """Initialize an unresolved value.

        Args:
            factory: A callable invoked on first access and retried if it raises.
        """
        self._factory = factory
        self._value: tuple[T] | None = None
        self._lock = Lock()

    def get(self) -> T:
        # The cached tuple is published only after initialization and never replaced.
        """Return the cached value, initializing it once under a lock if needed."""
        if (value := self._value) is not None:
            return value[0]

        with self._lock:
            # Another caller may have initialized the value while we waited.
            if self._value is None:
                self._value = (self._factory(),)
            return self._value[0]
