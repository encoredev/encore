"""Encore Cloud SDK for Python — infrastructure resources.

Declare infrastructure (SQL databases, Pub/Sub, object storage, Redis, cron
jobs, metrics, secrets, and config) as module-level variables. Encore's parser
discovers these declarations for provisioning and wiring, and this package's
runtime binding (``encore_sdk_core`` over PyO3) connects them to the
provisioned infrastructure at runtime.

Services are declared in language-agnostic ``encore.service.json`` files, not
in Python — this SDK provides infrastructure resources only.

Run your service with ``encore.run(app)`` to serve an ASGI app on the address
Encore assigns, start Pub/Sub subscriptions, and handle graceful shutdown with
Encore. Services without an HTTP API can call ``encore.run()`` with no
arguments::

    import encore
    from encore import pubsub, secrets
    from encore.storage import postgres
    from fastapi import FastAPI

    db = postgres.Database("orders", migrations="./migrations")
    events = pubsub.Topic("order-events")
    api_key = secrets.Secret("ApiKey")

    app = FastAPI()

    if __name__ == "__main__":
        encore.run(app)

If you run your app with your own HTTP server instead, call
``await encore.start()`` once from your startup hook to start Pub/Sub
subscriptions.
"""

from __future__ import annotations

import importlib
import sys
from typing import TYPE_CHECKING, Any

from ._schema import Sensitive

# Importing the package builds the runtime, so a misconfigured process fails
# at once. Not under pytest, which imports the package for its plugin before
# the runtime may be built (see encore.testing.pytest_plugin): there each
# subpackage is imported when first used.
if TYPE_CHECKING or "_pytest" not in sys.modules:
    from . import (
        clients,
        config,
        cron,
        env,
        errs,
        gateway,
        logs,
        metrics,
        pubsub,
        redaction,
        reqctx,
        secrets,
        shutdown,
        storage,
        tracing,
    )
    from ._run import listen_addr, run
    from .internal.runtime import EncoreError, version
    from .internal.startup import start

if TYPE_CHECKING:
    from . import testing

__all__ = [
    "config",
    "storage",
    "pubsub",
    "redaction",
    "clients",
    "cron",
    "env",
    "errs",
    "gateway",
    "logs",
    "metrics",
    "reqctx",
    "secrets",
    "shutdown",
    "testing",
    "tracing",
    "EncoreError",
    "Sensitive",
    "listen_addr",
    "run",
    "start",
    "version",
]

#: The subpackages imported when first used.
_SUBMODULES = {
    "config",
    "clients",
    "cron",
    "env",
    "errs",
    "gateway",
    "logs",
    "metrics",
    "pubsub",
    "redaction",
    "reqctx",
    "secrets",
    "shutdown",
    "storage",
    "testing",
    "tracing",
}

#: The module each of the package's other names is from.
_NAMES = {
    "EncoreError": ".internal.runtime",
    "listen_addr": "._run",
    "run": "._run",
    "start": ".internal.startup",
    "version": ".internal.runtime",
}


def __getattr__(name: str) -> Any:
    """Import a subpackage or symbol's defining module on first use."""
    if name in _SUBMODULES:
        return importlib.import_module(f".{name}", __name__)
    module = _NAMES.get(name)
    if module is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    value = getattr(importlib.import_module(module, __name__), name)
    globals()[name] = value
    return value


def __dir__() -> list[str]:
    """Return all public package names, whether or not already imported."""
    return sorted({*globals(), *__all__})
