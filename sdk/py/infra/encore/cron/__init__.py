"""Cron jobs.

Typical usage example::

    from encore import cron

    CLEANUP = cron.Job("cleanup", path="/internal/cleanup", title="Nightly cleanup", every="24h")

A cron job is a parse-time declaration: Encore discovers it and, when the job
is due, sends a ``POST`` request to ``path`` on the declaring service. There is
no runtime client. A ``Job`` exposes its declared properties as read-only
attributes so you can register your HTTP route from ``job.path`` and keep the
route in sync with Encore's schedule.

Each request includes an idempotency key in ``IDEMPOTENCY_KEY_HEADER`` — a
unique execution ID that stays the same across retries of the same run. Jobs
that must not execute twice can deduplicate using this key::

    @app.post(CLEANUP.path)
    async def cleanup(request: Request) -> None:
        key = request.headers.get(cron.IDEMPOTENCY_KEY_HEADER)
        ...

``TRIGGER_HEADER`` indicates why the job was triggered (``scheduled`` or
``manual``). Both headers are set exclusively by Encore; gateways strip them
from external client requests.

Locally, a job only runs on schedule if declared with ``run_in={"local": True}``
while an Encore session is running, though developers can override this locally
in either direction. Run ``encore cron trigger <name>`` to trigger a job
immediately with both headers set.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import TypedDict

__all__ = ["IDEMPOTENCY_KEY_HEADER", "TRIGGER_HEADER", "Job", "RunIn"]

IDEMPOTENCY_KEY_HEADER = "x-encore-cron-execution"
"""Header carrying the execution's idempotency key (preserved across retries)."""

TRIGGER_HEADER = "x-encore-cron-trigger"
"""Header indicating why the job ran: ``"scheduled"`` or ``"manual"``."""


class RunIn(TypedDict, total=False):
    """Environments in which a cron job runs on schedule.

    Cron jobs always run on schedule in deployed environments; locally, they
    only run on schedule when ``local`` is ``True``. Pass this as a dict
    literal on :class:`Job` (``run_in={"local": True}``) so Encore's static
    analyzer can read it.
    """

    local: bool
    """Whether to run on schedule during local development sessions. Defaults
    to ``False``; developers can override this locally in either direction."""


class Job:
    """A scheduled HTTP request declared at module scope."""

    def __init__(
        self,
        name: str,
        *,
        path: str,
        title: str | None = None,
        every: str | None = None,
        schedule: str | None = None,
        tags: Mapping[str, str] | None = None,
        run_in: RunIn | None = None,
    ) -> None:
        """Declare a cron job with either an interval or a cron schedule.

        Args:
            name: The cron job's resource name.
            path: The service endpoint path to invoke via ``POST`` (must start
                with ``/``).
            title: Optional human-readable title, written as a string literal.
            every: Fixed interval between runs, written as a string literal
                such as ``"30m"`` or ``"24h"``. Must be a positive whole number
                of minutes that divides 24 hours evenly. Mutually exclusive
                with ``schedule``.
            schedule: Cron expression defining the schedule. Mutually exclusive
                with ``every``.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
            run_in: Environments where the job runs on schedule (for example,
                ``{"local": True}``). Must be written as a dict literal so
                Encore's static analyzer can read it.

        Raises:
            ValueError: If both or neither of ``every`` and ``schedule`` are
                set, or if ``path`` does not start with ``/``.
        """
        if (every is None) == (schedule is None):
            raise ValueError("set exactly one of `every` or `schedule`")
        if not path.startswith("/"):
            raise ValueError("`path` must start with `/`")
        self._name = name
        self._path = path
        self._title = title
        self._every = every
        self._schedule = schedule
        self._run_in = RunIn(**(run_in or {}))

    # Read-only: Encore schedules the job from its declaration in the source,
    # so a changed path would not be the one it requests.

    @property
    def name(self) -> str:
        """The cron job's resource name."""
        return self._name

    @property
    def path(self) -> str:
        """The service path Encore calls with ``POST`` when the job is due."""
        return self._path

    @property
    def title(self) -> str | None:
        """The human-readable title, if specified."""
        return self._title

    @property
    def every(self) -> str | None:
        """The interval between runs (for example, ``"24h"``), if specified."""
        return self._every

    @property
    def schedule(self) -> str | None:
        """The cron expression, if specified."""
        return self._schedule

    @property
    def run_in(self) -> RunIn:
        """The declared schedule environments (overridable locally by developers)."""
        return RunIn(**self._run_in)
